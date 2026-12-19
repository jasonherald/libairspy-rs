//! In-memory flash for both CLI writers. Addresses and page boundaries
//! are checked independently of the production constants.

use super::program::{Flash, Target};
use libairspy_rs::Error;

pub(super) const SECTOR: usize = 65_536;

pub(super) fn image(len: usize) -> Vec<u8> {
    let mut data = vec![0xa5; len];
    data[..4].copy_from_slice(&0x1009_1fe0_u32.to_le_bytes());
    data[4..8].copy_from_slice(&0x81_u32.to_le_bytes());
    data
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    Erase,
    Write(u32),
    ShortRead(u32),
    Disconnect(u32),
    Corrupt(usize),
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(super) enum Step {
    Erased(Target),
    Programmed(u32),
    Reading(u32),
}

pub(super) struct FakeFlash {
    #[cfg(unix)]
    pub on_step: fn(Step),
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
            #[cfg(unix)]
            on_step: |_| {},
            erases: 0,
            writes: Vec::new(),
            reads: Vec::new(),
            memory: vec![0x55; 3 * SECTOR],
            fault: None,
            region: 0..0,
        }
    }
}

impl Flash for &mut FakeFlash {
    fn erase(&mut self, target: Target) -> libairspy_rs::Result<()> {
        self.erases += 1;
        assert_eq!(self.erases, 1, "unexpected erase retry");
        if self.fault == Some(Fault::Erase) {
            return Err(Error::Other);
        }
        self.region = match target {
            Target::Firmware => 0..SECTOR,
            Target::Calibration => 2 * SECTOR..3 * SECTOR,
        };
        self.memory[self.region.clone()].fill(0xff);
        #[cfg(unix)]
        (self.on_step)(Step::Erased(target));
        Ok(())
    }

    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()> {
        assert!(
            self.reads.is_empty(),
            "programmed after verification started"
        );
        assert_eq!(address % 256, 0);
        assert!((1..=256).contains(&page.len()));
        let start = address as usize;
        assert!(self.region.contains(&start) && start + page.len() <= self.region.end);
        self.writes.push((address, page.len()));
        if self.fault == Some(Fault::Write(address)) {
            return Err(Error::Other);
        }
        self.memory[start..start + page.len()].copy_from_slice(page);
        #[cfg(unix)]
        (self.on_step)(Step::Programmed(address));
        Ok(())
    }

    fn read(&mut self, address: u32, page: &mut [u8]) -> libairspy_rs::Result<()> {
        let start = address as usize;
        self.reads.push((address, page.len()));
        #[cfg(unix)]
        (self.on_step)(Step::Reading(address));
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
