//! In-memory flash for both CLI writers. Addresses and page boundaries
//! are checked independently of the production constants.

use super::program::{Flash, Target};
use libairspy_rs::{Error, RadioRole, SelectionError, TransferError, UsbLocation};

/// Every way a verified open can fail. Neither writer may erase or
/// program after any of them.
pub(super) fn selection_failures() -> Vec<SelectionError> {
    const SERIAL: u64 = 0x1234_5678_90AB_CDEF;
    let radio = || UsbLocation::new("001", 8, None);
    vec![
        SelectionError::ZeroSerial,
        SelectionError::Scan(Error::Busy),
        SelectionError::Open {
            radio: radio(),
            role: RadioRole::Unknown,
            error: Error::Busy,
        },
        SelectionError::SerialRead {
            radio: radio(),
            role: RadioRole::Unknown,
            error: Error::Busy,
        },
        SelectionError::UnusableSerial {
            radio: radio(),
            role: RadioRole::Unknown,
        },
        SelectionError::NoMatch,
        SelectionError::Ambiguous,
        SelectionError::Claim {
            serial: SERIAL,
            error: Error::Busy,
        },
        SelectionError::Identity {
            serial: SERIAL,
            error: Error::Busy,
        },
        SelectionError::Mismatch {
            descriptor: SERIAL,
            board: SERIAL + 1,
        },
        // The verified open no longer returns these two.
        SelectionError::Unidentified,
        SelectionError::Device(Error::Busy),
    ]
}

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

// Check clap first. Bypass only its confirmation rule in this test fixture
// so an unconfirmed request also reaches the writer's independent check.
pub(super) fn unconfirmed_write(command: clap::Command, value: &str) -> clap::ArgMatches {
    let args = ["t", "-w", value];
    let error = command
        .clone()
        .try_get_matches_from(args)
        .expect_err("missing --force");
    assert_eq!(
        error.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    assert!(error.to_string().contains("--force"));
    command
        .mut_arg("write", |arg| {
            arg.requires(clap::builder::Resettable::Reset)
        })
        .try_get_matches_from(args)
        .expect("simulate missing confirmation")
}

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
    /// The write at this address gets no answer before its timeout.
    WriteTimeout(u32),
    ShortRead(u32),
    Disconnect(u32),
    Corrupt(usize),
}

#[derive(Clone, Copy)]
pub(super) enum Step {
    /// The first read of a flash that has not been erased: a backup,
    /// or the look at a record before it is replaced.
    Reading,
    Erased(Target),
    Programmed(u32),
    /// The first read after the erase.
    Verifying,
}

pub(super) struct FakeFlash {
    pub releases: usize,
    pub off_attempts: usize,
    pub on_step: Box<dyn FnMut(Step)>,
    pub erases: usize,
    pub writes: Vec<(u32, usize)>,
    /// Reads since the erase, or all of them where nothing was erased.
    pub reads: Vec<(u32, usize)>,
    /// What was read before the erase.
    pub reads_before_erase: Vec<(u32, usize)>,
    pub memory: Vec<u8>,
    pub fault: Option<Fault>,
    region: std::ops::Range<usize>,
}

// Keep the simulated flash available for assertions after the CLI has
// released its handle. Borrowing the state alone would hide a leaked handle.
pub(super) struct FakeHandle<'a> {
    flash: &'a mut FakeFlash,
    rx_off: bool,
}

impl Drop for FakeHandle<'_> {
    fn drop(&mut self) {
        self.flash.releases += 1;
    }
}

impl FakeFlash {
    pub fn open(&mut self) -> FakeHandle<'_> {
        FakeHandle {
            flash: self,
            rx_off: false,
        }
    }

    pub fn new() -> Self {
        Self {
            releases: 0,
            off_attempts: 0,
            on_step: Box::new(|_| {}),
            erases: 0,
            writes: Vec::new(),
            reads: Vec::new(),
            reads_before_erase: Vec::new(),
            memory: vec![0x55; (CALIBRATION_SECTOR + 1) * SECTOR],
            fault: None,
            region: 0..0,
        }
    }
}

impl Flash for FakeHandle<'_> {
    fn confirm_rx_off(&mut self) -> libairspy_rs::Result<()> {
        self.flash.off_attempts += 1;
        if self.flash.fault == Some(Fault::ReceiverOff) {
            return Err(Error::Other);
        }
        self.rx_off = true;
        Ok(())
    }

    fn erase(&mut self, target: Target) -> libairspy_rs::Result<()> {
        assert!(self.rx_off, "erase without confirmed receiver OFF");
        self.flash.erases += 1;
        assert_eq!(self.flash.erases, 1, "unexpected erase retry");
        self.flash.reads_before_erase = std::mem::take(&mut self.flash.reads);
        if self.flash.fault == Some(Fault::Erase) {
            return Err(Error::Other);
        }
        self.flash.region = match target {
            Target::Firmware => 0..SECTOR,
            Target::Calibration => CALIBRATION_SECTOR * SECTOR..(CALIBRATION_SECTOR + 1) * SECTOR,
        };
        self.flash.memory[self.flash.region.clone()].fill(0xff);
        (self.flash.on_step)(Step::Erased(target));
        Ok(())
    }

    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()> {
        assert!(
            self.flash.reads.is_empty(),
            "programmed after verification started"
        );
        assert_eq!(address % PAGE, 0);
        assert!((1..=PAGE as usize).contains(&page.len()));
        let start = address as usize;
        assert!(self.flash.region.contains(&start) && start + page.len() <= self.flash.region.end);
        self.flash.writes.push((address, page.len()));
        if self.flash.fault == Some(Fault::Write(address)) {
            return Err(Error::Other);
        }
        if self.flash.fault == Some(Fault::WriteTimeout(address)) {
            // nusb reports a transfer that ran into its timeout as cancelled.
            return Err(Error::Transfer(TransferError::Cancelled));
        }
        self.flash.memory[start..start + page.len()].copy_from_slice(page);
        (self.flash.on_step)(Step::Programmed(address));
        Ok(())
    }

    fn read(&mut self, address: u32, page: &mut [u8]) -> libairspy_rs::Result<()> {
        let start = address as usize;
        self.flash.reads.push((address, page.len()));
        if self.flash.reads.len() == 1 {
            (self.flash.on_step)(if self.flash.erases == 0 {
                Step::Reading
            } else {
                Step::Verifying
            });
        }
        match self.flash.fault {
            Some(Fault::ShortRead(at)) if at == address => {
                return Err(Error::TransferLengthMismatch {
                    expected: page.len(),
                    actual: page.len() - 1,
                });
            }
            Some(Fault::Disconnect(at)) if at == address => return Err(Error::NotFound),
            Some(Fault::Corrupt(at)) if (start..start + page.len()).contains(&at) => {
                self.flash.memory[at] ^= 1;
            }
            _ => {}
        }
        page.copy_from_slice(&self.flash.memory[start..start + page.len()]);
        Ok(())
    }
}
