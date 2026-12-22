//! Shared erase, program and readback sequence. This code never writes
//! progress output and never retries an erase.

use libairspy_rs::Device;
use libairspy_rs::spiflash::{self, PAGE_SIZE, SECTOR_SIZE};

use crate::calib_cli::{CALIB_LEN, CALIB_OFFSET, CALIB_SECTOR};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Firmware,
    Calibration,
}

impl Target {
    fn address(self) -> u32 {
        match self {
            Self::Firmware => 0,
            Self::Calibration => CALIB_OFFSET,
        }
    }

    fn recovery(self) -> &'static str {
        match self {
            Self::Firmware => {
                "Firmware may be incomplete. Keep the radio powered. Check the image and backup before retrying."
            }
            Self::Calibration => {
                "Calibration may be incomplete. Check the record against your backup before retrying."
            }
        }
    }
}

pub(super) trait Flash {
    fn confirm_rx_off(&mut self) -> libairspy_rs::Result<()>;
    fn erase(&mut self, target: Target) -> libairspy_rs::Result<()>;
    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()>;
    fn read(&mut self, address: u32, page: &mut [u8]) -> libairspy_rs::Result<()>;
}

impl Flash for Device {
    fn confirm_rx_off(&mut self) -> libairspy_rs::Result<()> {
        self.stop_rx()
    }

    fn erase(&mut self, target: Target) -> libairspy_rs::Result<()> {
        match target {
            Target::Firmware => self.spiflash_erase(),
            Target::Calibration => self.spiflash_erase_sector(CALIB_SECTOR),
        }
    }

    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()> {
        self.spiflash_write(address, page)
    }

    fn read(&mut self, address: u32, page: &mut [u8]) -> libairspy_rs::Result<()> {
        // The driver rejects short reads with TransferLengthMismatch.
        self.spiflash_read(address, page)
    }
}

/// Install only after the plan has been flushed. Both CLI writers share
/// a process-wide handler. A pre-existing handler is not ours to replace.
/// The ctrlc termination feature also covers SIGTERM and SIGHUP on Unix.
pub(super) fn protect_write() -> Result<(), String> {
    static PROTECTION: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    PROTECTION
        .get_or_init(|| {
            ctrlc::try_set_handler(|| {})
                .map_err(|e| format!("cannot protect flash update from interruption: {e}"))
        })
        .clone()
}

/// Confirm receiver OFF on the verified handle before either erase.
/// Both supported regions start on a page boundary. Finish all writes
/// before comparing any page, so a later write cannot invalidate a check.
///
/// This function owns the handle through verification and drops it on
/// every return. The `Flash` implementation handles cleanup on drop.
/// For `Device`, that cleanup is best effort. It must preserve the
/// programming result and never retry an erase.
pub(super) fn replace(
    mut device: impl Flash,
    target: Target,
    data: &[u8],
    protect: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let valid = match target {
        Target::Firmware => (1..=SECTOR_SIZE as usize).contains(&data.len()),
        Target::Calibration => data.len() == CALIB_LEN,
    };
    if !valid {
        return Err("invalid flash replacement length".into());
    }
    let start = target.address();
    spiflash::validate_range(start, data.len()).map_err(|_| "replacement exceeds flash bounds")?;
    let pages = || (start..).step_by(PAGE_SIZE).zip(data.chunks(PAGE_SIZE));
    let recovery = target.recovery();
    device
        .confirm_rx_off()
        .map_err(|e| format!("cannot confirm receiver OFF before erase: {e}"))?;
    protect()?;
    device
        .erase(target)
        .map_err(|e| format!("erase failed at 0x{start:06X}: {e}. {recovery}"))?;
    for (address, page) in pages() {
        device
            .program(address, page)
            .map_err(|e| format!("write failed at 0x{address:06X}: {e}. {recovery}"))?;
    }
    let mut buffer = [0; PAGE_SIZE];
    for (address, page) in pages() {
        let actual = &mut buffer[..page.len()];
        device
            .read(address, actual)
            .map_err(|e| format!("verification read failed at 0x{address:06X}: {e}. {recovery}"))?;
        if let Some(index) = actual.iter().zip(page).position(|(a, b)| a != b) {
            let offset = address as usize + index;
            return Err(format!(
                "verification mismatch at 0x{offset:06X}: expected 0x{:02X}, read 0x{:02X}. {recovery}",
                page[index], actual[index]
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
