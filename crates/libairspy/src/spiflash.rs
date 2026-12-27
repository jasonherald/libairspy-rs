//! SPI flash access for the Airspy R2 and Mini.
//!
//! [`Device::spiflash_read`] and [`Device::spiflash_write`] each issue one
//! USB request of 1 to 256 bytes. Unaligned requests may cross a page
//! boundary. The [reference firmware] splits programming at physical page
//! boundaries. An empty buffer or a range outside flash is rejected before
//! USB access, even on firmware that accepts other address spaces.
//!
//! # Before writing or erasing
//!
//! Back up the radio and keep exclusive access to the [`Device`] for the
//! entire erase, program and readback sequence. Call [`Device::stop_rx`]
//! and check its result **on each new handle** and again after RX, even
//! when [`Device::is_streaming`] is false. Opening a device cannot confirm
//! that a previous process switched the receiver off. Writes and erases
//! return [`Error::Busy`] until OFF succeeds and RX workers are joined.
//! If OFF fails, retry [`Device::stop_rx`] before programming.
//! Flash reads remain available during RX.
//!
//! Only one flash request can run at a time on a given handle. After
//! parameter validation, a competing call returns [`Error::Busy`] without
//! waiting or sending a USB request. If a panic poisoned the flash lock,
//! calls return [`Error::Thread`]. The lock is released between requests,
//! so callers must coordinate multi-request operations themselves.
//!
//! # Timing
//!
//! The reference firmware starts an erase and answers at once. It answers
//! the next flash request, whichever it is, when the erase has finished.
//! The flash chips that the firmware accepts may take up to two seconds
//! for that, so the driver allows each flash request five seconds. The C
//! library allows 500 ms. A request that gets no answer in that time
//! returns [`Error::Transfer`], and its [`kind`](Error::kind) is
//! [`ErrorKind::TimedOut`](crate::ErrorKind::TimedOut). The driver sends
//! each request once and leaves the decision to repeat it to the caller.
//!
//! # Larger transfers
//!
//! For larger operations, check the **entire** range with [`validate_range`]
//! before the first transfer or erase. The CLI tools then transfer chunks of
//! at most [`PAGE_SIZE`] bytes. The raw methods do not retry or verify writes.
//!
//! ```no_run
//! use libairspy_rs::{Device, Result, spiflash};
//!
//! fn read_range(device: &Device, address: u32, data: &mut [u8]) -> Result<()> {
//!     spiflash::validate_range(address, data.len())?;
//!     let addresses = (address..).step_by(spiflash::PAGE_SIZE);
//!     for (start, chunk) in addresses.zip(data.chunks_mut(spiflash::PAGE_SIZE)) {
//!         device.spiflash_read(start, chunk)?;
//!     }
//!     Ok(())
//! }
//! ```
//!
//! [reference firmware]: https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/w25q80bv.c

use std::sync::{MutexGuard, TryLockError};

use crate::commands::Command;
use crate::transfer::{NO_WINDEX, NO_WVALUE};
use crate::{Device, Error, Result};

/// Addressable flash in bytes (`W25Q80BV_NUM_BYTES`, `common/w25q80bv.h`).
pub const CAPACITY: u32 = 0x10_0000;

/// Maximum payload of one USB read or write, in bytes.
/// `W25Q80BV_PAGE_LEN` in `common/w25q80bv.h`, checked by both handlers
/// in `airspy_m0/airspy_usb_req.c`.
pub const PAGE_SIZE: usize = 256;

/// Bytes erased per sector (`MAX_SECTOR_SIZE_64KB` in
/// `usb_vendor_request_erase_sector_spiflash`, `airspy_m0/airspy_usb_req.c`).
pub const SECTOR_SIZE: u32 = 64 * 1024;

/// Sector numbers accepted by [`Device::spiflash_erase_sector`].
/// `MIN_SECTOR` through `MAX_SECTOR` in `airspy_m0/airspy_usb_req.c`,
/// also specified by `airspy_spiflash_erase_sector` in `airspy.h`.
pub const ERASABLE_SECTORS: core::ops::RangeInclusive<u16> = 2..=13;

/// Check a nonempty flash range, which may span multiple USB requests.
/// Returns [`Error::InvalidParam`] for an empty, overflowing or out-of-bounds
/// range. This checks addressability only. It does not authorize an erase.
pub fn validate_range(address: u32, length: usize) -> Result<()> {
    let length = u32::try_from(length).map_err(|_| Error::InvalidParam)?;
    if length == 0 || address.checked_add(length).is_none_or(|end| end > CAPACITY) {
        return Err(Error::InvalidParam);
    }
    Ok(())
}

/// Validate one request before splitting its address into the high
/// (`wValue`) and low (`wIndex`) halves, as in `airspy.c`.
fn request_address(address: u32, length: usize) -> Result<(u16, u16)> {
    if length > PAGE_SIZE {
        return Err(Error::InvalidParam);
    }
    validate_range(address, length)?;
    let [a, b, c, d] = address.to_be_bytes();
    Ok((u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])))
}

impl Device {
    // Never queue a destructive request to run later. Keep the guard
    // through the USB response, including for reads that could race a write.
    fn try_lock_flash(&self) -> Result<MutexGuard<'_, ()>> {
        self.flash_lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Error::Busy,
            TryLockError::Poisoned(_) => Error::Thread,
        })
    }

    fn flash_out(&self, command: Command, value: u16, index: u16, data: &[u8]) -> Result<()> {
        // RX transitions require &mut self. Workers can clear the running
        // flag concurrently, but only the owner can join and remove them.
        if self.stream_workers().is_some() || !self.rx_off_confirmed {
            return Err(Error::Busy);
        }
        let _guard = self.try_lock_flash()?;
        self.out_setter(command, value, index, data)
    }

    /// Request a firmware erase (`airspy_spiflash_erase`).
    ///
    /// **Destructive.** The command carries no address or length. The
    /// [Airspy rc10-6 firmware](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/airspy_m0/airspy_usb_req.c#L217-L227)
    /// erases the first 64 KiB, including any bytes beyond the image.
    /// Confirm the installed firmware's behavior and prepare the complete
    /// replacement image and a backup before issuing this command.
    /// Requires [idle RX and exclusive flash access](crate::spiflash#before-writing-or-erasing).
    /// A conflict returns [`Error::Busy`] before USB access.
    pub fn spiflash_erase(&self) -> Result<()> {
        self.flash_out(Command::SpiflashErase, NO_WVALUE, NO_WINDEX, &[])
    }

    /// Erase one 64 KiB sector (`airspy_spiflash_erase_sector`).
    ///
    /// **Destructive.** Sector 2 contains calibration. Only sectors 2
    /// through 13 are valid. Other values return [`Error::InvalidParam`]
    /// without USB access.
    /// Requires [idle RX and exclusive flash access](crate::spiflash#before-writing-or-erasing).
    /// A conflict returns [`Error::Busy`] before USB access.
    ///
    /// The reference firmware added this command in [rc8]. A device that
    /// stalls it returns [`Error::Transfer`]. No other erase is attempted.
    ///
    /// [rc8]: https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc8/airspy_m0/airspy_usb_req.c
    pub fn spiflash_erase_sector(&self, sector: u16) -> Result<()> {
        if !ERASABLE_SECTORS.contains(&sector) {
            return Err(Error::InvalidParam);
        }
        self.flash_out(Command::SpiflashEraseSector, sector, NO_WINDEX, &[])
    }

    /// Program 1 to 256 bytes in one USB request (`airspy_spiflash_write`).
    ///
    /// **Destructive.** A valid write can corrupt firmware or calibration.
    /// Prepare a backup first. This method neither erases nor verifies
    /// flash. An invalid length or any byte outside the first
    /// 1 MiB returns [`Error::InvalidParam`] without USB access. For larger
    /// writes, [validate the full range](validate_range) before splitting it.
    /// Requires [idle RX and exclusive flash access](crate::spiflash#before-writing-or-erasing).
    /// A conflict returns [`Error::Busy`] before USB access.
    pub fn spiflash_write(&self, address: u32, data: &[u8]) -> Result<()> {
        let (value, index) = request_address(address, data.len())?;
        self.flash_out(Command::SpiflashWrite, value, index, data)
    }

    /// Read 1 to 256 bytes in one USB request (`airspy_spiflash_read`).
    ///
    /// An invalid length or any byte outside the first 1 MiB returns
    /// [`Error::InvalidParam`] without USB access. For larger reads, see
    /// the [chunked example](crate::spiflash).
    /// Reads are allowed during RX. If another flash request is in progress
    /// on this device, the read returns [`Error::Busy`] without USB access.
    pub fn spiflash_read(&self, address: u32, buf: &mut [u8]) -> Result<()> {
        let (value, index) = request_address(address, buf.len())?;
        let _guard = self.try_lock_flash()?;
        let n = self.vendor_in(Command::SpiflashRead, value, index, buf)?;
        if n < buf.len() {
            return Err(Error::TransferLengthMismatch {
                expected: buf.len(),
                actual: n,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
