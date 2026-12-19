//! Device enumeration and lifecycle, ported from `airspy.c`'s
//! `airspy_list_devices` / `airspy_open_device` / `airspy_open_exit`.
//!
//! `airspy_open`/`airspy_close` pairs become RAII: [`Device::open`]
//! claims the interface, and dropping the [`Device`] releases it and
//! closes the handle. The Android `airspy_open_fd` path is out of
//! scope (see the design spec).

mod discovery;

use std::sync::{Arc, Mutex};

use crate::commands::{Command, SampleType};
use crate::error::{Error, Result};
use crate::stream::StreamWorkers;
use crate::transport::UsbTransport;

pub use discovery::{SelectionError, list_devices};

/// USB vendor id (`airspy_usb_vid` in airspy.c).
pub const AIRSPY_USB_VID: u16 = 0x1d50;
/// USB product id (`airspy_usb_pid` in airspy.c).
pub const AIRSPY_USB_PID: u16 = 0x60a1;

/// `STR_PREFIX_SERIAL_AIRSPY_SIZE` in airspy.c — chars before the hex
/// digits ("AIRSPY SN:").
const SERIAL_PREFIX_LEN: usize = 10;
/// `SERIAL_AIRSPY_EXPECTED_SIZE` in airspy.c — total serial-descriptor
/// length.
const SERIAL_EXPECTED_LEN: usize = 26;
/// `SERIAL_NUMBER_UNUSED` in airspy.c — `airspy_open_sn` treats serial
/// 0 as "no filter" and opens the first device found.
const SERIAL_NUMBER_UNUSED: u64 = 0;

/// USB interface claimed on open and released on close
/// (`libusb_claim_interface(dev_handle, 0)` in `airspy_open_device`,
/// `libusb_release_interface(usb_device, 0)` in `airspy_open_exit`).
const USB_INTERFACE: u8 = 0;

/// Map an `airspy_open_sn`-style serial argument to an optional filter:
/// `SERIAL_NUMBER_UNUSED` (0) means "open the first device".
const fn serial_filter(serial_number: u64) -> Option<u64> {
    if serial_number == SERIAL_NUMBER_UNUSED {
        None
    } else {
        Some(serial_number)
    }
}

/// Packing first shipped in v1.0.0-rc6. Only recognize the three older
/// public releases, as a tag or a zero-distance git describe string.
/// A development build or an unreadable version cannot prove the format.
/// <https://github.com/airspy/airspyone_firmware/releases/tag/v1.0.0-rc6>
fn predates_packing(version: &str) -> bool {
    let Some(tag) = version
        .strip_prefix("AirSpy NOS ")
        .and_then(|s| s.split_ascii_whitespace().next())
    else {
        return false;
    };
    let release = match tag.split_once("-0-g") {
        Some((release, hash))
            if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            release
        }
        Some(_) => return false,
        None => tag,
    };
    matches!(release, "v1.0.0-rc3" | "v1.0.0-rc4" | "v1.0.0-rc5")
}

/// Fallback rate table from `airspy_open_init` (airspy.c), used when
/// the firmware `AIRSPY_GET_SAMPLERATES` query fails.
const FALLBACK_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];

/// `airspy_get_samplerates` (airspy.c): non-IQ sample types — RAW
/// included — see the firmware rates doubled
/// (`!SAMPLE_TYPE_IS_IQ(device->sample_type)` → `buffer[i] *= 2`).
/// The non-IQ rate multiplier in `airspy_get_samplerates`'s
/// `buffer[i] *= 2` (airspy.c).
const NON_IQ_RATE_FACTOR: u32 = 2;

fn rates_for_sample_type(rates: &[u32], sample_type: SampleType) -> Vec<u32> {
    let is_iq = matches!(sample_type, SampleType::Float32Iq | SampleType::Int16Iq);
    rates
        .iter()
        // wrapping_mul: C's uint32_t multiply wraps on overflow.
        .map(|&r| {
            if is_iq {
                r
            } else {
                r.wrapping_mul(NON_IQ_RATE_FACTOR)
            }
        })
        .collect()
}

/// Cap on the firmware-reported rate count: a control transfer's
/// wLength is a `u16`, so more than `u16::MAX / 4` words cannot
/// arrive in one read (`airspy_read_samplerates_from_fw` in airspy.c
/// passes `count * sizeof(uint32_t)` through that cast, truncating).
const MAX_SAMPLERATE_COUNT: u32 = (u16::MAX as u32) / 4;

/// Decode little-endian `u32` sample rates from the bytes actually
/// transferred, dropping any partial trailing word (C leaves the tail
/// of its buffer uninitialized on a short read; we simply omit it).
fn samplerates_from_le_bytes(raw: &[u8]) -> Vec<u32> {
    let (words, _) = raw.as_chunks::<4>();
    words.iter().copied().map(u32::from_le_bytes).collect()
}

/// Parse an Airspy serial-number string descriptor into its `u64`
/// serial, mirroring the C library: the descriptor must be exactly
/// [`SERIAL_EXPECTED_LEN`] chars, and the tail after the prefix is fed
/// through `strtoull(_, _, 16)` — parsing stops at the first non-hex
/// character and fails only when no digit was consumed at all.
fn parse_serial(descriptor: &str) -> Option<u64> {
    if descriptor.len() < SERIAL_EXPECTED_LEN {
        return None;
    }
    // C reads through libusb_get_string_descriptor_ascii into a
    // 27-byte buffer, which writes at most 26 chars — an over-long
    // descriptor arrives truncated to exactly SERIAL_EXPECTED_LEN and
    // is accepted. nusb returns the full string, so truncate to match.
    // `get` refuses (rather than panicking) if a cut lands off a
    // character boundary; the descriptor is ASCII in practice.
    let descriptor = descriptor.get(..SERIAL_EXPECTED_LEN)?;
    // C skips SERIAL_PREFIX_LEN raw bytes without validating their
    // content.
    let tail = descriptor.get(SERIAL_PREFIX_LEN..)?;
    strtoull_16(tail)
}

/// The `strtoull(start, &end, 16)` contract the C serial parse relies
/// on: skip leading whitespace, accept one optional sign ('-' negates
/// with unsigned wraparound), accept an optional `0x`/`0X` prefix when
/// a hex digit follows it, then consume hex digits greedily. `None`
/// iff no digit was consumed (C's `start == end` reject path).
fn strtoull_16(s: &str) -> Option<u64> {
    // C isspace(): space, \t, \n, \v, \f, \r — one char wider than
    // Rust's is_ascii_whitespace(), which lacks vertical tab.
    let s = s.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
    let (negative, s) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (s.starts_with('-'), rest),
        None => (false, s),
    };
    // The prefix is consumed only when a hex digit follows; bare "0x"
    // parses as the digit '0' with 'x' left unconsumed.
    let s = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_hexdigit()) => rest,
        _ => s,
    };
    let digits: &str = s
        .find(|c: char| !c.is_ascii_hexdigit())
        .map_or(s, |end| &s[..end]);
    if digits.is_empty() {
        return None;
    }
    // At most 16 hex digits fit in the 26-char descriptor, so the
    // parse cannot overflow u64 (strtoull would saturate; unreachable
    // at this input length).
    let value = u64::from_str_radix(digits, 16).ok()?;
    Some(if negative {
        value.wrapping_neg()
    } else {
        value
    })
}

/// An open Airspy device with interface 0 claimed.
///
/// Dropping the device releases the interface and closes the USB
/// handle (`airspy_open_exit` semantics).
pub struct Device {
    handle: Arc<dyn UsbTransport>,
    supported_samplerates: Vec<u32>,
    workers: Option<StreamWorkers>,
    /// Opening a handle cannot rule out RX left on by a previous process.
    /// Only an acknowledged OFF and completed teardown establish idle RX.
    pub(crate) rx_off_confirmed: bool,
    /// Serialize flash requests from callers sharing this handle.
    pub(crate) flash_lock: Mutex<()>,
    sample_type: SampleType,
    /// Firmware packing mode. A failed request leaves the mode unknown
    /// until an explicit setter or a retry before RX succeeds.
    pub(crate) packing_enabled: Option<bool>,
}

impl core::fmt::Debug for Device {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The transport's Debug may print internal pointers; keep
        // the output stable and address-free.
        f.debug_struct("Device")
            .field("supported_samplerates", &self.supported_samplerates)
            .field(
                "streaming",
                &self.workers.as_ref().is_some_and(|w| w.shared.running()),
            )
            .finish_non_exhaustive()
    }
}

impl Device {
    /// The supported sample rates for the currently selected sample
    /// type (`airspy_get_samplerates`; the C length/count two-call
    /// protocol collapses into a Vec).
    ///
    /// Like C, every non-IQ type — including RAW — reports the cached
    /// firmware rates doubled (`!SAMPLE_TYPE_IS_IQ` in airspy.c).
    #[must_use]
    pub fn samplerates(&self) -> Vec<u32> {
        rates_for_sample_type(&self.supported_samplerates, self.sample_type)
    }

    /// `airspy_read_samplerates_from_fw`: a 4-byte count query
    /// (wIndex = 0) followed by a count-word read (wIndex = count).
    fn read_samplerates_from_fw(&self) -> Result<Vec<u32>> {
        let mut count_raw = [0u8; 4];
        let n = self.vendor_in(Command::GetSamplerates, 0, 0, &mut count_raw)?;
        if n < 1 {
            // C: result < 1 → AIRSPY_ERROR_OTHER.
            return Err(Error::Other);
        }
        let count = u32::from_le_bytes(count_raw).min(MAX_SAMPLERATE_COUNT);
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut raw = vec![0u8; count as usize * 4];
        // count ≤ MAX_SAMPLERATE_COUNT < u16::MAX, so the fallback is
        // unreachable — it exists only to keep this conversion
        // panic-free without an unwrap.
        let index = u16::try_from(count).unwrap_or(u16::MAX);
        let n = self.vendor_in(Command::GetSamplerates, 0, index, &mut raw)?;
        if n < 1 {
            return Err(Error::Other);
        }
        Ok(samplerates_from_le_bytes(&raw[..n]))
    }

    /// Complete construction over an already-configured transport:
    /// `airspy_open_init`'s post-open half — defaults, then the
    /// samplerate cache with its fixed fallback pair. Test builds use
    /// this directly with a mock transport.
    pub(crate) fn from_transport(handle: Arc<dyn UsbTransport>) -> Self {
        let mut device = Self {
            handle,
            supported_samplerates: Vec::new(),
            workers: None,
            rx_off_confirmed: false,
            flash_lock: Mutex::new(()),
            sample_type: SampleType::Float32Iq,
            packing_enabled: None,
        };
        // airspy_open_init caches the firmware rate table at open,
        // falling back to a fixed pair when the query fails.
        device.supported_samplerates = device
            .read_samplerates_from_fw()
            .unwrap_or_else(|_| FALLBACK_SAMPLERATES.to_vec());
        // Like airspy_open_init, disable packing after reading the rate
        // table. The R2 keeps this setting across handles (#73). Leave
        // non-streaming uses available even if the request failed.
        if let Err(err) = device.stream_packing() {
            tracing::warn!(
                ?err,
                "could not disable packing on open, will retry before RX"
            );
        }
        device
    }

    /// Use the same wire-format check on open and when retrying before RX.
    /// A stall alone says nothing about the retained mode. Only firmware
    /// known to predate packing can safely skip the acknowledgement.
    pub(crate) fn stream_packing(&mut self) -> Result<bool> {
        if let Some(enabled) = self.packing_enabled {
            return Ok(enabled);
        }
        match self.set_packing(false) {
            Ok(()) => {}
            Err(Error::Transfer(nusb::transfer::TransferError::Stall))
                if self.version_string().is_ok_and(|v| predates_packing(&v)) =>
            {
                self.packing_enabled = Some(false);
            }
            Err(err) => return Err(err),
        }
        Ok(false)
    }

    /// Borrow the underlying USB transport; the vendor-request layer
    /// in `transfer.rs` builds on this.
    pub(crate) fn usb_handle(&self) -> &dyn UsbTransport {
        self.handle.as_ref()
    }

    /// Clone the shared transport for the reader thread.
    pub(crate) fn usb_handle_arc(&self) -> Arc<dyn UsbTransport> {
        Arc::clone(&self.handle)
    }

    /// Select the delivered sample format (`airspy_set_sample_type`).
    ///
    /// C assigns unconditionally and its consumer reads the field per
    /// buffer (racing any mid-stream change); this port latches the
    /// type when [`Device::start_rx`] runs, so changing it during an
    /// active stream is refused with [`Error::Busy`] rather than
    /// silently deferred.
    pub fn set_sample_type(&mut self, sample_type: SampleType) -> Result<()> {
        if self.is_streaming() {
            return Err(Error::Busy);
        }
        self.sample_type = sample_type;
        Ok(())
    }

    /// The currently selected sample format.
    #[must_use]
    pub fn sample_type(&self) -> SampleType {
        self.sample_type
    }

    /// The undoubled firmware rate table (the values
    /// `airspy_set_samplerate` matches literal rates against).
    pub(crate) fn raw_samplerates(&self) -> &[u32] {
        &self.supported_samplerates
    }

    /// Streaming worker accessors for `stream.rs`.
    pub(crate) fn stream_workers(&self) -> Option<&StreamWorkers> {
        self.workers.as_ref()
    }

    pub(crate) fn set_stream_workers(&mut self, workers: Option<StreamWorkers>) {
        self.workers = workers;
    }

    pub(crate) fn take_stream_workers(&mut self) -> Option<StreamWorkers> {
        self.workers.take()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // airspy_close stops streaming before airspy_open_exit releases
        // interface 0. release_interface is a no-op for the nusb
        // transport — dropping the Arc'd Interface (with this Device)
        // releases the claim and closes the handle.
        let _ = self.stop_rx();
        let _ = self.handle.release_interface(USB_INTERFACE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_pre_packing_releases_can_skip_confirmation() {
        for version in [
            "AirSpy NOS v1.0.0-rc3",
            "AirSpy NOS v1.0.0-rc4 2015-03-22",
            "AirSpy NOS v1.0.0-rc5-0-g123abcd 2015-05-20",
        ] {
            assert!(predates_packing(version), "{version}");
        }
        for version in [
            "",
            "AirSpy NOS v1.0.0-rc5-1-g123abcd",
            "AirSpy NOS v1.0.0-rc5-0-g",
            "AirSpy NOS v1.0.0-rc50",
            "AirSpy NOS v1.0.0-rc6",
            "AirSpy NOS v1.0.0-rc10-0-g946184a 2016-09-19",
            "custom v1.0.0-rc5",
        ] {
            assert!(!predates_packing(version), "{version}");
        }
    }

    #[test]
    fn usb_ids_match_c_constants() {
        // airspy_usb_vid / airspy_usb_pid in airspy.c.
        assert_eq!(AIRSPY_USB_VID, 0x1d50);
        assert_eq!(AIRSPY_USB_PID, 0x60a1);
    }

    #[test]
    fn parses_wellformed_serial_descriptor() {
        // SERIAL_AIRSPY_EXPECTED_SIZE (26) chars: a 10-char prefix
        // (STR_PREFIX_SERIAL_AIRSPY_SIZE) then 16 hex digits.
        assert_eq!(
            parse_serial("AIRSPY SN:0123456789ABCDEF"),
            Some(0x0123_4567_89AB_CDEF)
        );
        assert_eq!(
            parse_serial("AIRSPY SN:00000000644064DC"),
            Some(0x6440_64DC)
        );
        // strtoull accepts lowercase hex too.
        assert_eq!(
            parse_serial("AIRSPY SN:00000000644064dc"),
            Some(0x6440_64DC)
        );
    }

    #[test]
    fn rejects_serial_shorter_than_expected() {
        // C checks serial_number_len == SERIAL_AIRSPY_EXPECTED_SIZE
        // after a read that cannot exceed it, so short reads reject.
        assert_eq!(parse_serial("AIRSPY SN:123"), None);
        assert_eq!(parse_serial(""), None);
    }

    #[test]
    fn truncates_overlong_serial_like_c_buffer() {
        // libusb_get_string_descriptor_ascii writes at most 26 chars
        // into C's buffer, so a longer descriptor is truncated to 26
        // and accepted; nusb returns the whole string and we must
        // truncate to match.
        assert_eq!(
            parse_serial("AIRSPY SN:0123456789ABCDEF0"),
            Some(0x0123_4567_89AB_CDEF)
        );
        assert_eq!(
            parse_serial("AIRSPY SN:0123456789ABCDEF-EXTRA-JUNK"),
            Some(0x0123_4567_89AB_CDEF)
        );
    }

    #[test]
    fn rejects_serial_with_no_hex_digits() {
        // C rejects only when strtoull consumed nothing
        // (serial == 0 && start == end).
        assert_eq!(parse_serial("AIRSPY SN:ZZZZZZZZZZZZZZZZ"), None);
        // Whitespace alone consumes no digits either.
        assert_eq!(parse_serial("AIRSPY SN:                "), None);
        // A sign with no digits after it consumes nothing.
        assert_eq!(parse_serial("AIRSPY SN:-ZZZZZZZZZZZZZZZ"), None);
    }

    #[test]
    fn skips_leading_whitespace_like_strtoull() {
        assert_eq!(
            parse_serial("AIRSPY SN:  123456789ABCDE"),
            Some(0x12_3456_789A_BCDE)
        );
        assert_eq!(
            parse_serial("AIRSPY SN:\t 123456789ABCDE"),
            Some(0x12_3456_789A_BCDE)
        );
        // C isspace() includes vertical tab, which Rust's
        // is_ascii_whitespace() does not.
        assert_eq!(
            parse_serial("AIRSPY SN:\x0B 123456789ABCDE"),
            Some(0x12_3456_789A_BCDE)
        );
    }

    #[test]
    fn accepts_sign_like_strtoull() {
        assert_eq!(
            parse_serial("AIRSPY SN:+123456789ABCDEF"),
            Some(0x123_4567_89AB_CDEF)
        );
        // strtoull negates on '-' with unsigned wraparound.
        assert_eq!(
            parse_serial("AIRSPY SN:-1ZZZZZZZZZZZZZZ"),
            Some(1u64.wrapping_neg())
        );
    }

    #[test]
    fn accepts_hex_prefix_like_strtoull() {
        assert_eq!(
            parse_serial("AIRSPY SN:0x123456789ABCDE"),
            Some(0x12_3456_789A_BCDE)
        );
        assert_eq!(
            parse_serial("AIRSPY SN:0X123456789ABCDE"),
            Some(0x12_3456_789A_BCDE)
        );
        // "0x" not followed by a hex digit: strtoull consumes just the
        // "0" and stops, yielding 0 with digits consumed (accepted).
        assert_eq!(parse_serial("AIRSPY SN:0xZZZZZZZZZZZZZZ"), Some(0));
    }

    #[test]
    fn accepts_partial_hex_like_strtoull() {
        // Faithful strtoull semantics: parsing stops at the first
        // non-hex character, and the value parsed so far is accepted
        // as long as at least one digit was consumed.
        assert_eq!(parse_serial("AIRSPY SN:12ZZZZZZZZZZZZZZ"), Some(0x12));
    }

    #[test]
    fn zero_serial_parses_as_zero() {
        // All-zero digits: start != end, so C accepts serial 0.
        assert_eq!(parse_serial("AIRSPY SN:0000000000000000"), Some(0));
    }

    #[test]
    fn does_not_panic_on_multibyte_descriptor() {
        // The 10-byte skip must not panic when byte 10 falls inside a
        // multibyte character; C operates on raw bytes, we return None.
        let s = "AIRSPY SNé0123456789ABCDE"; // 'é' spans bytes 9–10; 26 bytes total
        assert_eq!(s.len(), SERIAL_EXPECTED_LEN);
        assert_eq!(parse_serial(s), None);
    }

    #[test]
    fn zero_serial_is_the_unused_sentinel() {
        // SERIAL_NUMBER_UNUSED (0ULL) in airspy.c: airspy_open_sn(0)
        // opens the first device instead of matching serial 0.
        assert_eq!(serial_filter(0), None);
        assert_eq!(serial_filter(0x6440_64DC), Some(0x6440_64DC));
    }

    #[test]
    fn fallback_table_matches_c() {
        // airspy_open_init's fallback when the firmware rate query
        // fails: {10000000, 2500000}.
        assert_eq!(FALLBACK_SAMPLERATES, [10_000_000, 2_500_000]);
    }

    #[test]
    fn non_iq_types_double_the_rates_like_c() {
        use crate::commands::SampleType;
        let rates = [10_000_000, 2_500_000];
        assert_eq!(
            rates_for_sample_type(&rates, SampleType::Float32Iq),
            vec![10_000_000, 2_500_000]
        );
        assert_eq!(
            rates_for_sample_type(&rates, SampleType::Int16Iq),
            vec![10_000_000, 2_500_000]
        );
        for t in [
            SampleType::Float32Real,
            SampleType::Int16Real,
            SampleType::Uint16Real,
            SampleType::Raw,
        ] {
            assert_eq!(
                rates_for_sample_type(&rates, t),
                vec![20_000_000, 5_000_000],
                "non-IQ type {t:?} must double"
            );
        }
    }

    #[test]
    fn samplerate_words_parse_little_endian() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&10_000_000u32.to_le_bytes());
        raw.extend_from_slice(&2_500_000u32.to_le_bytes());
        assert_eq!(samplerates_from_le_bytes(&raw), vec![10_000_000, 2_500_000]);
    }

    #[test]
    fn partial_trailing_word_is_dropped() {
        // Only complete words actually transferred are surfaced; C
        // would leave the tail of its malloc'd buffer uninitialized.
        let mut raw = Vec::new();
        raw.extend_from_slice(&6_000_000u32.to_le_bytes());
        raw.extend_from_slice(&[0x01, 0x02]);
        assert_eq!(samplerates_from_le_bytes(&raw), vec![6_000_000]);
    }
}
