//! Firmware rate discovery, output rates and USB selection for `Device`.

use super::Device;
use crate::commands::Command;
use crate::error::{Error, Result};
use crate::stream::BULK_ENDPOINT;

/// Fallback rate table from `airspy_open_init` (airspy.c), used when
/// the firmware `AIRSPY_GET_SAMPLERATES` query fails.
const FALLBACK_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];

/// Smallest value treated as literal Hz by [`Device::set_samplerate`].
/// Smaller values are table indices (`MIN_SAMPLERATE_BY_VALUE` in `airspy.c`).
pub const MIN_SAMPLERATE_BY_VALUE: u32 = 1_000_000;

/// The non-IQ rate multiplier in `airspy_get_samplerates`'s
/// `buffer[i] *= 2` (airspy.c).
const NON_IQ_RATE_FACTOR: u32 = 2;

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

impl Device {
    pub(super) fn load_samplerates(&self) -> Vec<u32> {
        self.read_samplerates_from_fw()
            .unwrap_or_else(|_| FALLBACK_SAMPLERATES.to_vec())
    }

    /// The supported sample rates for the currently selected sample
    /// type (`airspy_get_samplerates`; the C length/count two-call
    /// protocol collapses into a Vec).
    ///
    /// Like C, every non-IQ type — including RAW — reports the cached
    /// firmware rates doubled (`!SAMPLE_TYPE_IS_IQ` in airspy.c). Select
    /// the sample type first. Pass a listed rate or its zero-based index
    /// to [`Device::set_samplerate`] while that type is selected.
    #[must_use]
    pub fn samplerates(&self) -> Vec<u32> {
        self.output_rates().collect()
    }

    /// Listing rates and resolving literal Hz must use the same units
    /// and table order. Iterate directly to avoid allocating on a set.
    fn output_rates(&self) -> impl Iterator<Item = u32> {
        let iq = self.sample_type.is_iq();
        self.supported_samplerates.iter().map(move |&rate| {
            if iq {
                rate
            } else {
                // Preserve airspy_get_samplerates' uint32_t arithmetic.
                rate.wrapping_mul(NON_IQ_RATE_FACTOR)
            }
        })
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

    /// Select a zero-based table index or an output rate in Hz.
    /// Values at or above [`MIN_SAMPLERATE_BY_VALUE`] are literal Hz.
    /// Call [`Device::set_sample_type`] first.
    ///
    /// Literal Hz select the first matching entry in [`Device::samplerates`]
    /// for the active type. C's `airspy_set_samplerate` always searches the
    /// undoubled IQ table, which can select twice the requested rate for
    /// real or RAW output. To select a particular firmware entry across
    /// sample types, pass its index.
    ///
    /// Rates absent from the active table use the firmware's kHz request.
    /// This uses twice the output rate for IQ and the output rate itself
    /// for real and RAW. Support for these requests depends on firmware.
    pub fn set_samplerate(&self, samplerate: u32) -> Result<()> {
        let mut value = samplerate;
        if value >= MIN_SAMPLERATE_BY_VALUE {
            if let Some(i) = self.output_rates().position(|rate| rate == value) {
                value = u32::try_from(i).map_err(|_| Error::InvalidParam)?;
            } else {
                if self.sample_type().is_iq() {
                    value = value.wrapping_mul(2);
                }
                value /= 1000;
            }
        }
        // C clears the bulk endpoint halt before the request and ignores
        // the result. nusb's Endpoint::clear_halt claims the endpoint and
        // must NOT run while transfers are in flight on it, so we skip the
        // clear while streaming: a running stream is not halted, and
        // resetting its host data toggle mid-flight would corrupt it
        // (issue #75, finding #2). The common case — set the rate before
        // start_rx — is unaffected. Like C, the clear's result is ignored.
        if !self.is_streaming() {
            let _ = self.usb_handle().clear_halt(BULK_ENDPOINT);
        }
        // C passes the u32 into libusb's u16 wIndex — same truncation.
        #[allow(clippy::cast_possible_truncation)]
        self.in_setter(Command::SetSamplerate, value as u16)
    }
}

#[cfg(test)]
mod tests;
