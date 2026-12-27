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
use crate::stream::{RxStatus, StreamWorkers};
use crate::transport::UsbTransport;

pub use crate::control::{
    AIRSPY_RX_FREQ_RANGE_HZ, DOCUMENTED_FREQ_RANGE_HZ, LINEARITY_GAIN_MAX, LNA_GAIN_MAX,
    MIXER_GAIN_MAX, SENSITIVITY_GAIN_MAX, VGA_GAIN_MAX,
};
pub use discovery::{RadioRole, SelectionError, UsbLocation, list_devices};
pub use samplerate::{MAX_SAMPLERATE_INDEX, MIN_SAMPLERATE_BY_VALUE};

/// USB vendor id (`airspy_usb_vid` in airspy.c).
pub const AIRSPY_USB_VID: u16 = 0x1d50;
/// USB product id (`airspy_usb_pid` in airspy.c).
pub const AIRSPY_USB_PID: u16 = 0x60a1;

/// `SERIAL_NUMBER_UNUSED` in airspy.c — `airspy_open_sn` treats serial
/// 0 as "no filter" and opens the first device found.
const SERIAL_NUMBER_UNUSED: u64 = 0;

/// USB interface claimed on open and released on close
/// (`libusb_claim_interface(dev_handle, 0)` in `airspy_open_device`,
/// `libusb_release_interface(usb_device, 0)` in `airspy_open_exit`).
pub(crate) const USB_INTERFACE: u8 = 0;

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

/// An open Airspy device with interface 0 claimed.
///
/// Dropping the device releases the interface and closes the USB
/// handle (`airspy_open_exit` semantics). Drop can block. If cleanup from
/// `rx_stream_async()` is pending, the RX owner finishes it and releases
/// the interface in the background. A device with failed rate discovery
/// cannot start RX. Dropping it skips the automatic receiver OFF request.
///
/// Gain and AGC setters on a shared device wait for each other. A
/// [manual or preset update](Device::set_manual_gain) keeps the gain
/// lock through the last request or the first failure. Other controls
/// and sample delivery do not take this lock.
pub struct Device {
    handle: Arc<dyn UsbTransport>,
    supported_samplerates: Result<samplerate::SampleRates>,
    workers: Option<StreamWorkers>,
    #[cfg(any(feature = "smol", feature = "tokio"))]
    pub(crate) async_rx: Option<Box<crate::stream::PendingRx>>,
    /// Last successfully started session, including after its workers exit.
    pub(crate) rx_status: Option<Arc<RxStatus>>,
    /// Opening a handle cannot rule out RX left on by a previous process.
    /// Only an acknowledged OFF and completed teardown establish idle RX.
    pub(crate) rx_off_confirmed: bool,
    /// Serialize flash requests from callers sharing this handle.
    pub(crate) flash_lock: Mutex<()>,
    /// Serialize gain and AGC commands independently of RX and flash.
    pub(crate) gain_lock: Mutex<()>,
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
            .field("streaming", &self.is_streaming())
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
            #[cfg(any(feature = "smol", feature = "tokio"))]
            async_rx: None,
            rx_status: None,
            rx_off_confirmed: false,
            flash_lock: Mutex::new(()),
            gain_lock: Mutex::new(()),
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

    /// Use the same wire-format check on open and when retrying before RX.
    /// A stall alone says nothing about the retained mode. Only firmware
    /// known to predate packing can safely skip the acknowledgement.
    pub(crate) fn stream_packing(&mut self) -> Result<bool> {
        if let Some(enabled) = self.packing_enabled {
            return Ok(enabled);
        }
        Self::restore_unpacked(self.usb_handle())?;
        self.packing_enabled = Some(false);
        Ok(false)
    }

    pub(crate) fn restore_unpacked(handle: &dyn UsbTransport) -> Result<()> {
        match crate::control::in_setter(handle, crate::commands::Command::SetPacking, 0) {
            Err(Error::Transfer(nusb::transfer::TransferError::Stall))
                if crate::board::legacy_version_matches(handle, predates_packing)
                    .unwrap_or(false) =>
            {
                Ok(())
            }
            result => result,
        }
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
    /// silently deferred. After cancelling an async stream, collect
    /// pending cleanup before changing the format.
    pub fn set_sample_type(&mut self, sample_type: SampleType) -> Result<()> {
        if self.rx_format_busy() {
            return Err(Error::Busy);
        }
        self.sample_type = sample_type;
        Ok(())
    }

    /// The async owner keeps the latched format until cleanup is collected,
    /// even after a stop reason has closed sample delivery.
    pub(crate) fn rx_format_busy(&self) -> bool {
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if self.async_rx.is_some() {
            return true;
        }
        self.is_streaming()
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
        #[cfg(any(feature = "smol", feature = "tokio"))]
        if let Some(pending) = self.async_rx.take() {
            pending.close_device();
            return;
        }
        // airspy_close stops streaming before airspy_open_exit releases
        // interface 0. release_interface is a no-op for the nusb
        // transport — dropping the Arc'd Interface (with this Device)
        // releases the claim and closes the handle.
        // A failed rate probe leaves a handle for diagnostics and recovery.
        // Closing it should not change receiver state. Always reap any workers.
        if self.supported_samplerates.is_ok() || self.workers.is_some() {
            let _ = self.stop_rx();
        }
        // Dropping Device inside its callback detaches the workers. The
        // reader retains the interface through its automatic OFF.
        if self.workers.is_none() {
            let _ = self.handle.release_interface(USB_INTERFACE);
        }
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
    fn zero_serial_is_the_unused_sentinel() {
        // SERIAL_NUMBER_UNUSED (0ULL) in airspy.c: airspy_open_sn(0)
        // opens the first device instead of matching serial 0.
        assert_eq!(serial_filter(0), None);
        assert_eq!(serial_filter(0x6440_64DC), Some(0x6440_64DC));
    }
}
