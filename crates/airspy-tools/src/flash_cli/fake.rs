//! In-memory flash for both CLI writers. Addresses and page boundaries
//! are checked independently of the production constants.

use super::program::{Flash, Target};
use libairspy_rs::Error;

// Airspy firmware v1.0.0-rc10-6, common/w25q80bv.h: W25Q80BV_PAGE_LEN.
// The host caps xfer_len at this size in airspy_spiflash.c.
pub(super) const PAGE: u32 = 256;
// airspy_m0/airspy_usb_req.c: MAX_SECTOR_SIZE_64KB in
// usb_vendor_request_erase_sector_spiflash.
pub(super) const SECTOR: usize = 64 * 1024;

// airspy-tools/src/airspy_calibrate.c: airspy_spiflash_erase_sector(device, 2),
// AIRSPY_FLASH_CALIB_OFFSET and sizeof(airspy_calib_t). Keep the sector
// and byte address separate to catch a write to the wrong sector.
const CALIBRATION_SECTOR: usize = 2;
pub(super) const RECORD_ADDRESS: u32 = 0x20000;
pub(super) const RECORD_LEN: usize = 12;
pub(super) const RECORD: std::ops::Range<usize> =
    RECORD_ADDRESS as usize..RECORD_ADDRESS as usize + RECORD_LEN;
pub(super) const RECORD_TRANSFER: (u32, usize) = (RECORD_ADDRESS, RECORD_LEN);

// Exercise the shortest possible final page after two complete pages.
pub(super) const IMAGE_LEN: usize = 2 * PAGE as usize + 1;
pub(super) const IMAGE_TRANSFERS: [(u32, usize); 3] =
    [(0, PAGE as usize), (PAGE, PAGE as usize), (2 * PAGE, 1)];

pub(super) fn image(len: usize) -> Vec<u8> {
    let mut data = vec![0xa5; len];
    data[..4].copy_from_slice(&0x1009_1fe0_u32.to_le_bytes());
    data[4..8].copy_from_slice(&0x81_u32.to_le_bytes());
    data
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    ReceiverOff,
    Erase,
    Write(u32),
    ShortRead(u32),
    Disconnect(u32),
    Corrupt(usize),
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    Erased(Target),
    Programmed(u32),
    Verifying,
}

pub(super) struct FakeFlash {
    pub rx_off: bool,
    pub on_step: Box<dyn FnMut(Step)>,
    pub erases: usize,
    pub writes: Vec<(u32, usize)>,
    pub reads: Vec<(u32, usize)>,
    pub memory: Vec<u8>,
    pub fault: Option<Fault>,
    region: std::ops::Range<usize>,
}

impl FakeFlash {
    pub fn new() -> Self {
        Self {
            rx_off: false,
            on_step: Box::new(|_| {}),
            erases: 0,
            writes: Vec::new(),
            reads: Vec::new(),
            memory: vec![0x55; (CALIBRATION_SECTOR + 1) * SECTOR],
            fault: None,
            region: 0..0,
        }
    }
}

impl Flash for &mut FakeFlash {
    fn confirm_rx_off(&mut self) -> libairspy_rs::Result<()> {
        if self.fault == Some(Fault::ReceiverOff) {
            return Err(Error::Other);
        }
        self.rx_off = true;
        Ok(())
    }

    fn erase(&mut self, target: Target) -> libairspy_rs::Result<()> {
        assert!(self.rx_off, "erase without confirmed receiver OFF");
        self.erases += 1;
        assert_eq!(self.erases, 1, "unexpected erase retry");
        if self.fault == Some(Fault::Erase) {
            return Err(Error::Other);
        }
        self.region = match target {
            Target::Firmware => 0..SECTOR,
            Target::Calibration => CALIBRATION_SECTOR * SECTOR..(CALIBRATION_SECTOR + 1) * SECTOR,
        };
        self.memory[self.region.clone()].fill(0xff);
        (self.on_step)(Step::Erased(target));
        Ok(())
    }

    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()> {
        assert!(
            self.reads.is_empty(),
            "programmed after verification started"
        );
        assert_eq!(address % PAGE, 0);
        assert!((1..=PAGE as usize).contains(&page.len()));
        let start = address as usize;
        assert!(self.region.contains(&start) && start + page.len() <= self.region.end);
        self.writes.push((address, page.len()));
        if self.fault == Some(Fault::Write(address)) {
            return Err(Error::Other);
        }
        self.memory[start..start + page.len()].copy_from_slice(page);
        (self.on_step)(Step::Programmed(address));
        Ok(())
    }

    fn read(&mut self, address: u32, page: &mut [u8]) -> libairspy_rs::Result<()> {
        let start = address as usize;
        self.reads.push((address, page.len()));
        if self.reads.len() == 1 {
            (self.on_step)(Step::Verifying);
        }
        match self.fault {
            Some(Fault::ShortRead(at)) if at == address => {
                return Err(Error::TransferLengthMismatch {
                    expected: page.len(),
                    actual: page.len() - 1,
                });
            }
            Some(Fault::Disconnect(at)) if at == address => return Err(Error::NotFound),
            Some(Fault::Corrupt(at)) if (start..start + page.len()).contains(&at) => {
                self.memory[at] ^= 1;
            }
            _ => {}
        }
        page.copy_from_slice(&self.memory[start..start + page.len()]);
        Ok(())
    }
}
