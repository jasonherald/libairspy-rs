//! Firmware rate discovery, output rates and USB selection for `Device`.

use nusb::transfer::TransferError;

use super::{Device, nos_release};
use crate::board::legacy_version_matches;
use crate::commands::Command;
use crate::error::{Error, Result};
use crate::stream::BULK_ENDPOINT;
use crate::transfer::vendor_in;
use crate::transport::UsbTransport;

/// Fixed IQ indices in rc3, before `GET_SAMPLERATES` was added in rc4.
/// <https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc3/common/airspy_commands.h#L40-L42>
const RC3_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];

/// Smallest value treated as literal Hz by [`Device::set_samplerate`].
/// Smaller values are table indices (`MIN_SAMPLERATE_BY_VALUE` in `airspy.c`).
pub const MIN_SAMPLERATE_BY_VALUE: u32 = 1_000_000;

/// Largest firmware table index. The active table can be shorter.
/// From rc7 onward, the firmware interprets USB indices starting at
/// [64](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/airspy_conf.h#L46)
/// as rates in kHz.
pub const MAX_SAMPLERATE_INDEX: u16 = 63;

/// One IQ sample consumes two ADC samples. In airspy.c, both
/// `airspy_get_samplerates` (real and RAW output) and
/// `airspy_set_samplerate` (IQ output to ADC Hz) use this ratio.
const ADC_SAMPLES_PER_IQ: u32 = 2;

/// `samplerate /= 1000` in `airspy_set_samplerate` (airspy.c).
const HZ_PER_KHZ: u32 = 1_000;

/// Both the count and the entries are little-endian `uint32_t` words.
/// <https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/airspy_m0/airspy_usb_req.c#L826-L866>
const WORD_BYTES: usize = size_of::<u32>();

#[derive(Debug)]
pub(super) enum SampleRates {
    Firmware(Vec<u32>),
    LegacyRc3,
}

fn read_exact(handle: &dyn UsbTransport, index: u16, data: &mut [u8]) -> Result<()> {
    let actual = vendor_in(handle, Command::GetSamplerates, 0, index, data)?;
    if actual != data.len() {
        return Err(Error::TransferLengthMismatch {
            expected: data.len(),
            actual,
        });
    }
    Ok(())
}

impl SampleRates {
    pub(super) fn read(handle: &dyn UsbTransport) -> Result<Self> {
        let mut count = [0; WORD_BYTES];
        match read_exact(handle, 0, &mut count) {
            // C assumes R2 rates on every query failure. Only an unsupported
            // count request on identified rc3 firmware permits that inference.
            Err(Error::Transfer(TransferError::Stall)) => {
                if legacy_version_matches(handle, |v| nos_release(v) == Some("v1.0.0-rc3"))? {
                    return Ok(Self::LegacyRc3);
                }
                return Err(Error::Transfer(TransferError::Stall));
            }
            result => result?,
        }
        let count = u32::from_le_bytes(count);
        let count = u16::try_from(count)
            .ok()
            .filter(|&n| (1..=MAX_SAMPLERATE_INDEX + 1).contains(&n))
            .ok_or(Error::InvalidSamplerateCount { count })?;
        let mut raw = vec![0; usize::from(count) * WORD_BYTES];
        read_exact(handle, count, &mut raw)?;
        let (words, _) = raw.as_chunks::<WORD_BYTES>();
        let rates = words
            .iter()
            .enumerate()
            .map(|(index, &word)| {
                let hz = u32::from_le_bytes(word);
                if hz == 0 || hz.checked_mul(ADC_SAMPLES_PER_IQ).is_none() {
                    return Err(Error::InvalidSamplerate { index, hz });
                }
                Ok(hz)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::Firmware(rates))
    }

    fn iq_rates(&self) -> &[u32] {
        match self {
            Self::Firmware(rates) => rates,
            Self::LegacyRc3 => &RC3_SAMPLERATES,
        }
    }
}

impl Device {
    /// Whether the rates come from the fixed rc3 firmware configuration.
    /// Only a stalled count query and an identified `AirSpy NOS v1.0.0-rc3`
    /// release qualify. This is false for both a reported table and a
    /// failed probe. Use [`Device::try_samplerates`] to check availability.
    #[must_use]
    pub fn samplerates_inferred(&self) -> bool {
        matches!(self.supported_samplerates, Ok(SampleRates::LegacyRc3))
    }

    /// The supported sample rates for the currently selected sample
    /// type (`airspy_get_samplerates`; the C length/count two-call
    /// protocol collapses into a Vec).
    ///
    /// Like C, every non-IQ type — including RAW — reports the cached
    /// firmware rates doubled (`!SAMPLE_TYPE_IS_IQ` in airspy.c). Select
    /// the sample type first. Pass a listed rate at or above 1 MHz or
    /// its zero-based index to [`Device::set_samplerate`] while that type
    /// is selected. Use the index for rates below 1 MHz. Check
    /// [`Device::samplerates_inferred`] for legacy firmware.
    ///
    /// Returns an empty list when discovery failed. Prefer
    /// [`Device::try_samplerates`] to obtain the original error.
    #[must_use]
    pub fn samplerates(&self) -> Vec<u32> {
        self.try_samplerates().unwrap_or_default()
    }

    /// Return the active format's complete, nonempty table or the original
    /// discovery error. A failed probe disables rate selection and RX on
    /// this handle. Reopen the device to retry discovery.
    pub fn try_samplerates(&self) -> Result<Vec<u32>> {
        Ok(self.output_rates()?.collect())
    }

    pub(crate) fn iq_samplerates(&self) -> Result<&[u32]> {
        self.supported_samplerates
            .as_ref()
            .map(SampleRates::iq_rates)
            .map_err(Clone::clone)
    }

    /// Listing rates and resolving literal Hz must use the same units
    /// and table order. Iterate directly to avoid allocating on a set.
    fn output_rates(&self) -> Result<impl Iterator<Item = u32>> {
        let iq = self.sample_type.is_iq();
        Ok(self.iq_samplerates()?.iter().map(move |&rate| {
            if iq {
                rate
            } else {
                // Every cached rate was checked for both output formats.
                rate * ADC_SAMPLES_PER_IQ
            }
        }))
    }

    /// Resolve the USB `wIndex` and output Hz together, before any USB I/O.
    fn encode_samplerate(&self, request: u32) -> Result<(u16, u32)> {
        let mut rates = self.output_rates()?;
        let (index, hz) = if request < MIN_SAMPLERATE_BY_VALUE {
            let index = usize::try_from(request).map_err(|_| Error::InvalidParam)?;
            let hz = rates.nth(index).ok_or(Error::InvalidParam)?;
            (index, hz)
        } else if let Some(index) = rates.position(|rate| rate == request) {
            (index, request)
        } else {
            return Ok((self.adc_khz(request)?, request));
        };
        let index = u16::try_from(index).map_err(|_| Error::InvalidParam)?;
        if index > MAX_SAMPLERATE_INDEX {
            return Err(Error::InvalidParam);
        }
        Ok((index, hz))
    }

    // Unlike C, never round down to kHz or wrap into a table index.
    fn adc_khz(&self, output_hz: u32) -> Result<u16> {
        let adc_hz = if self.sample_type.is_iq() {
            output_hz
                .checked_mul(ADC_SAMPLES_PER_IQ)
                .ok_or(Error::InvalidParam)?
        } else {
            output_hz
        };
        if !adc_hz.is_multiple_of(HZ_PER_KHZ) {
            return Err(Error::InvalidParam);
        }
        u16::try_from(adc_hz / HZ_PER_KHZ).map_err(|_| Error::InvalidParam)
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
    /// For rates absent from the active table, the firmware must support
    /// the requested ADC rate in whole kHz. IQ output uses twice the
    /// requested rate, so 500 Hz steps are exact. Real and RAW output
    /// require 1,000 Hz steps.
    ///
    /// Returns [`Error::InvalidParam`] before USB access for an index
    /// outside the table or above [`MAX_SAMPLERATE_INDEX`], or an off-table
    /// ADC rate that cannot be expressed exactly in 16-bit kHz.
    /// Use [`Device::select_samplerate`] to also obtain the output Hz.
    /// If rate discovery failed, both setters return that error before
    /// any USB I/O, even for a literal off-table rate.
    pub fn set_samplerate(&self, samplerate: u32) -> Result<()> {
        self.select_samplerate(samplerate).map(|_| ())
    }

    /// Apply the same request as [`Device::set_samplerate`] and return
    /// the selected output rate in Hz after the USB request succeeds.
    /// This resolves an index using the active sample type's cached table.
    /// The result describes the configuration. Actual throughput can vary.
    pub fn select_samplerate(&self, request: u32) -> Result<u32> {
        let (index, hz) = self.encode_samplerate(request)?;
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
        self.in_setter(Command::SetSamplerate, index)?;
        Ok(hz)
    }
}

#[cfg(test)]
mod tests;
