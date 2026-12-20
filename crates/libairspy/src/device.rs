//! Device enumeration and lifecycle, ported from `airspy.c`'s
//! `airspy_list_devices` / `airspy_open_device` / `airspy_open_exit`.
//!
//! `airspy_open`/`airspy_close` pairs become RAII: [`Device::open`]
//! claims the interface, and dropping the [`Device`] releases it and
//! closes the handle. The Android `airspy_open_fd` path is out of
//! scope (see the design spec).

mod discovery;
mod samplerate;

use std::sync::{Arc, Mutex};

use crate::commands::SampleType;
use crate::error::{Error, Result};
use crate::stream::StreamWorkers;
use crate::transport::UsbTransport;

pub use discovery::{SelectionError, list_devices};
pub use samplerate::{MAX_SAMPLERATE_INDEX, MIN_SAMPLERATE_BY_VALUE};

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

/// Both legacy probes require a release tag or its zero-distance
/// git describe form. A development build cannot prove a capability.
fn nos_release(version: &str) -> Option<&str> {
    let tag = version
        .strip_prefix("AirSpy NOS ")?
        .split_ascii_whitespace()
        .next()?;
    match tag.split_once("-0-g") {
        Some((release, hash))
            if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Some(release)
        }
        Some(_) => None,
        None => Some(tag),
    }
}

/// Packing first shipped in v1.0.0-rc6.
/// <https://github.com/airspy/airspyone_firmware/releases/tag/v1.0.0-rc6>
fn predates_packing(version: &str) -> bool {
    matches!(
        nos_release(version),
        Some("v1.0.0-rc3" | "v1.0.0-rc4" | "v1.0.0-rc5")
    )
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
/// handle (`airspy_open_exit` semantics). A device with failed rate discovery
/// cannot start RX. Dropping it skips the automatic receiver OFF request.
pub struct Device {
    handle: Arc<dyn UsbTransport>,
    supported_samplerates: Result<samplerate::SampleRates>,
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
    /// Complete `airspy_open_init` over a claimed transport. Test builds
    /// use this directly with a mock transport.
    pub(crate) fn from_transport(handle: Arc<dyn UsbTransport>) -> Self {
        // Preserve the original probe error for rate selection and RX.
        // Inventory and verified firmware recovery still need this handle.
        let supported_samplerates = samplerate::SampleRates::read(handle.as_ref());
        let mut device = Self {
            handle,
            supported_samplerates,
            workers: None,
            rx_off_confirmed: false,
            flash_lock: Mutex::new(()),
            sample_type: SampleType::Float32Iq,
            packing_enabled: None,
        };
        // Like airspy_open_init, disable packing after reading the rate
        // table. The R2 keeps this setting across handles (#73). Leave
        // non-streaming uses available even if the request failed.
        if let Err(err) = &device.supported_samplerates {
            tracing::warn!(
                ?err,
                "sample-rate discovery failed, RX unavailable on this handle"
            );
        } else if let Err(err) = device.stream_packing() {
            tracing::warn!(
                ?err,
                "could not disable packing on open, will retry before RX"
            );
        }
        device
    }

    /// Confirm the packing mode before committing to a capture destination.
    ///
    /// Returns the cached mode without USB traffic if it is known. If rate
    /// discovery failed, returns its error. Otherwise an unknown mode requires
    /// a stopped receiver and a retry of the unpacked default, as in
    /// [`Device::start_rx`]. This does not start RX.
    pub fn confirm_stream_packing(&mut self) -> Result<bool> {
        self.iq_samplerates()?;
        if self.packing_enabled.is_none() && !self.rx_off_confirmed {
            self.stop_rx()?;
        }
        self.stream_packing()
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
                if crate::board::legacy_version_matches(self.usb_handle(), predates_packing)
                    .unwrap_or(false) =>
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
        // A failed rate probe leaves a handle for diagnostics and recovery.
        // Closing it should not change receiver state. Always reap any workers.
        if self.supported_samplerates.is_ok() || self.workers.is_some() {
            let _ = self.stop_rx();
        }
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
}
