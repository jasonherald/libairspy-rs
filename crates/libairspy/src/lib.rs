//! Pure Rust USB driver for Airspy R2 and Mini receivers, built on
//! `nusb` with no C dependency. Blocking and callback reception work
//! with the default features.
//!
//! ## Capture up to eight IQ blocks
//!
//! This example expects one radio and a passive antenna. It switches bias
//! power off, selects the first advertised IQ rate and tunes to 100 MHz.
//! Each block holds interleaved I and Q values. The limit counts blocks,
//! so waiting for the next block can still take time. For a timed wait,
//! see the callback example on [`Device::start_rx`].
//!
//! ```no_run
//! use libairspy_rs::{Device, commands::SampleType, reader::SampleBlock};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let (mut radio, serial) = Device::open_verified(None)?;
//!     radio.set_rf_bias(false)?;
//!     radio.set_sample_type(SampleType::Int16Iq)?;
//!     let rate_hz = radio.select_samplerate(0)?;
//!     radio.set_freq(100_000_000)?;
//!     radio.set_linearity_gain(10)?;
//!
//!     const BLOCKS: usize = 8;
//!     let mut count = 0;
//!     let mut received = 0;
//!     for block in radio.rx_blocks()?.take(BLOCKS) {
//!         let SampleBlock::Int16(iq) = block.samples else {
//!             return Err("unexpected sample format".into());
//!         };
//!         count += 1;
//!         received += iq.len() / 2;
//!     }
//!
//!     // Iterator drop joins the workers. Check OFF explicitly as well.
//!     let stopped = radio.stop_rx();
//!     let end = radio.rx_termination().ok_or("missing RX report")?;
//!     println!("RX termination: {end:?}");
//!     stopped?;
//!     let lost = end.dropped_samples.ok_or("RX workers still running")?;
//!     println!("{serial:016X} at {rate_hz} Hz: {received} IQ pairs, {lost} lost to overruns");
//!     if count != BLOCKS {
//!         return Err("RX ended before the requested block count".into());
//!     }
//!     Ok(())
//! }
//! ```
//!
//! ## Selecting and configuring the radio
//!
//! - [`Device::open`] and [`Device::open_serial(0)`](Device::open_serial)
//!   select the first available radio. [`list_devices`] omits unreadable,
//!   malformed, zero and duplicate USB serials. A nonzero [`Device::open_serial`]
//!   request requires one readable match. For an identity check,
//!   [`Device::open_verified`] requires readable, nonzero serials
//!   on all candidates and verifies the selected board. Use `Some(serial)`
//!   for a unique match or `None` for exactly one radio.
//! - Set the sample type before reading [`Device::try_samplerates`].
//!   [`Device::select_samplerate`] accepts a zero-based table index (0–63,
//!   subject to the table length) or literal output Hz from 1,000,000
//!   upward. It returns the selected Hz. At the same index, real and RAW
//!   rates in ADC samples per second are twice the IQ rate in pairs per second.
//! - Gain control and bias power can persist across applications.
//!   [`Device::set_manual_gain`] disables both AGCs. Opening, stopping RX
//!   and dropping the handle leave bias power under application control.
//!   After any attempt to enable it, call [`Device::set_rf_bias`] with
//!   `false` and check the result, including on error paths.
//!
//! ## Delivery and shutdown
//!
//! [`Device::start_rx`] lends samples to a callback on the consumer thread.
//! [`Device::rx_blocks`] and the optional `tokio` and `smol` streams deliver
//! owned copies over bounded channels. Each of them borrows the device,
//! and its `device()` method reaches it meanwhile to retune or to change
//! gain, as in [`reader::BlockIter::device`]. A slow consumer can fill the ring.
//! [`stream::Transfer::dropped_samples`] reports gaps before each delivery.
//! After shutdown, [`RxTermination::dropped_samples`] includes those gaps
//! and any final overrun with no subsequent delivery. Use that total once.
//! A zero count cannot rule out USB errors or losses in application queues.
//!
//! With either async feature, `device.rx_stream_async().await` starts RX
//! off the executor. Await `stream.shutdown()` to check cleanup. Drop requests
//! background cleanup, which `device.finish_async_rx().await` can collect.
//! The blocking iterator and the runtime-specific constructors still wait
//! for workers when their adapters are dropped. After a
//! callback stream, call [`Device::stop_rx`] from the owner. Check
//! [`Device::rx_termination`] after teardown for the first stop reason
//! and cleanup failures, even if stopping succeeded. A new successful
//! start replaces that report.
//!
//! ## Testing without a radio
//!
//! The `test-util` feature adds the `test_util` module. Its
//! `SimulatedRadio` opens a real [`Device`] with no hardware, for the
//! tests of code that uses the driver: a test queues sample blocks and
//! stream failures, makes a chosen request fail and reads back what the
//! driver sent. Enable the feature under `[dev-dependencies]`.
//!
//! ## Differences from the C API
//!
//! - Both stock 47-tap IQ converters match test vectors generated with
//!   the [reference C implementation][reference] bit for bit.
//!   There are no `airspy_set_conversion_filter_float32` or
//!   `airspy_set_conversion_filter_int16` setters. For custom conversion,
//!   request real samples and apply your own DSP.
//! - The driver opens USB devices itself. It has no `airspy_open_fd`.
//!   The reference declares `airspy_config_read` and `airspy_config_write`
//!   without implementing them, so both are omitted.
//! - [`Device`] owns the USB handle and releases it on drop. The deprecated
//!   `airspy_init` and `airspy_exit` calls are unnecessary. Rust callbacks
//!   return `true` to continue and `false` to stop. C uses zero to continue.
//! - Literal rates use the active format's table. The C library looks up
//!   IQ rates even for real and RAW output. See [`Device::set_samplerate`].
//! - Each stream starts with zeroed filter history. The converters
//!   handle incomplete groups without reading past the buffer.
//!   Flash operations enforce [range and shutdown checks](spiflash).
//!
//! [reference]: https://github.com/airspy/airspyone_host/tree/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src
#![warn(missing_docs)]

pub mod board;
pub mod commands;
mod control;
pub mod conversion;
pub mod device;
pub mod error;
mod filters;
mod iqconverter_float;
mod iqconverter_int16;
mod peripherals;
pub mod reader;
pub mod spiflash;
pub mod stream;
#[cfg(feature = "smol")]
pub mod stream_smol;
#[cfg(feature = "tokio")]
pub mod stream_tokio;
#[cfg(feature = "test-util")]
pub mod test_util;
#[cfg(test)]
pub(crate) mod test_vectors;
mod transfer;
mod transport;

pub use board::PartIdSerial;
pub use conversion::Samples;
pub use device::{Device, RadioRole, SelectionError, UsbLocation, list_devices};
pub use error::{Error, ErrorKind, Result};
pub use nusb::transfer::TransferError;
pub use stream::{RxRetryCause, RxStopReason, RxTermination};

/// Library version, mirroring `airspy_lib_version` /
/// `airspy_lib_version_t` — reporting this crate's own version rather
/// than the C library's 1.0.12.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibVersion {
    /// `major_version`
    pub major: u32,
    /// `minor_version`
    pub minor: u32,
    /// `revision`
    pub revision: u32,
}

/// The version of this crate (`airspy_lib_version` semantics).
#[must_use]
pub fn lib_version() -> LibVersion {
    let parse = |s: &str| s.parse().unwrap_or(0);
    LibVersion {
        major: parse(env!("CARGO_PKG_VERSION_MAJOR")),
        minor: parse(env!("CARGO_PKG_VERSION_MINOR")),
        revision: parse(env!("CARGO_PKG_VERSION_PATCH")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lib_version_matches_crate_version() {
        let v = lib_version();
        assert_eq!(
            format!("{}.{}.{}", v.major, v.minor, v.revision),
            env!("CARGO_PKG_VERSION")
        );
    }
}
