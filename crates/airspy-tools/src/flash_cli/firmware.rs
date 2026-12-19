//! The reference firmware's `SPIFLASH_ERASE` always erases sector zero.
//! Only a whole firmware replacement may use that command.

use std::fs::File;
use std::io::{Read, Write};

use super::XFER_CHUNK;
use crate::gpio_cli::open_from_matches;

// Airspy v1.0.0-rc10-6, airspy_m0/airspy_usb_req.c,
// usb_vendor_request_erase_spiflash: the first 64 KiB sector.
const SECTOR_SIZE: u32 = 64 * 1024;

// common/LPC4370_M4_rom_to_ram.ld, MEMORY: rom and ram_local2.
// common/lpc43xx_rom_to_ram.ld places .vectors at the start of rom
// and __StackTop near the top of ram_local2.
const ROM_ORIGIN: usize = 0x0000_0000;
const RAM_ORIGIN: u32 = 0x1008_0000;
const RAM_END: u32 = RAM_ORIGIN + 72 * 1024;
// AAPCS32, "Stack constraints at a public interface".
const STACK_ALIGNMENT: u32 = 8;
// Armv7-M Architecture Reference Manual, "The vector table": the
// initial stack word and system exception slots through SysTick,
// followed by external interrupts. Handler bit zero selects Thumb.
const CORE_VECTOR_BYTES: usize = 16 * size_of::<u32>();
const THUMB_BIT: u32 = 1;

/// Replace the firmware using the confirmed arguments from
/// [`flash_command`](crate::flash_args::flash_command). This erases the
/// first 64 KiB even when the replacement image is shorter.
pub fn write_firmware(matches: &clap::ArgMatches) -> Result<(), String> {
    write_from_args(
        matches,
        || open_from_matches(matches),
        &mut std::io::stdout(),
    )
}

fn write_from_args<T: Flash>(
    matches: &clap::ArgMatches,
    open: impl FnOnce() -> Option<T>,
    output: &mut impl Write,
) -> Result<(), String> {
    let path = matches
        .get_one::<String>("write")
        .ok_or("missing firmware image")?;
    if !matches.get_flag("force") {
        return Err("firmware replacement requires --force".into());
    }
    let address = matches.get_one::<u32>("address").copied().unwrap_or(0);
    let serial = matches.get_one::<u64>("serial").copied();
    let file = File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("cannot inspect {path}: {e}"))?;
    if !metadata.is_file() {
        return Err("expected a regular firmware file".into());
    }
    update(address, metadata.len(), file, serial, open, output)
}

trait Flash {
    fn serial(&self) -> libairspy_rs::Result<u64>;
    fn erase(&mut self) -> libairspy_rs::Result<()>;
    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()>;
}

impl Flash for libairspy_rs::Device {
    fn serial(&self) -> libairspy_rs::Result<u64> {
        let [_, _, high, low] = self.partid_serialno()?.serial_no;
        Ok((u64::from(high) << 32) | u64::from(low))
    }

    fn erase(&mut self) -> libairspy_rs::Result<()> {
        self.spiflash_erase()
    }

    fn program(&mut self, address: u32, page: &[u8]) -> libairspy_rs::Result<()> {
        self.spiflash_write(address, page)
    }
}

fn update<T: Flash>(
    address: u32,
    size: u64,
    input: impl Read,
    requested: Option<u64>,
    open: impl FnOnce() -> Option<T>,
    output: &mut impl Write,
) -> Result<(), String> {
    let plan = WritePlan::stage(address, size, input)?;
    if requested == Some(0) {
        return Err("serial zero is a wildcard, specify the board serial".into());
    }
    let mut device = open().ok_or("cannot open the target radio")?;
    let serial = device
        .serial()
        .map_err(|e| format!("cannot identify the target radio: {e}"))?;
    if serial == 0 || requested.is_some_and(|s| s != serial) {
        return Err(format!(
            "unexpected board serial 0x{serial:016X}, refusing to erase"
        ));
    }
    plan.describe(serial, output)
        .map_err(|e| format!("cannot display the write plan: {e}"))?;
    plan.execute(&mut device)
}

/// Both ranges start at zero. The erase always spans `SECTOR_SIZE`,
/// while the program range ends at the last staged byte.
struct WritePlan {
    image: Vec<u8>,
}

impl WritePlan {
    fn stage(address: u32, size: u64, input: impl Read) -> Result<Self, String> {
        if address != 0 {
            return Err(
                "firmware writes must start at address 0 (erase always targets sector 0)".into(),
            );
        }
        if size == 0 || size > u64::from(SECTOR_SIZE) {
            return Err(format!(
                "expected a nonempty firmware image of at most {SECTOR_SIZE} bytes, got {size}"
            ));
        }

        // Read one extra byte to detect a growing file. Bound the read
        // before allocating or narrowing the file's reported size.
        let mut image = Vec::new();
        input
            .take(size + 1)
            .read_to_end(&mut image)
            .map_err(|e| format!("cannot read firmware image: {e}"))?;
        if image.len() as u64 != size {
            return Err("firmware file size changed during read".into());
        }
        check_vectors(&image)?;
        Ok(Self { image })
    }

    fn describe(&self, serial: u64, output: &mut impl Write) -> std::io::Result<()> {
        let length = self.image.len();
        writeln!(output, "Target Airspy serial 0x{serial:016X}")?;
        writeln!(
            output,
            "Erase   0x000000..=0x{:06X} ({SECTOR_SIZE} bytes)",
            SECTOR_SIZE - 1
        )?;
        writeln!(
            output,
            "Program 0x000000..=0x{:06X} ({length} bytes)",
            length - 1
        )?;
        if length < SECTOR_SIZE as usize {
            writeln!(
                output,
                "The remaining {} bytes in sector 0 will stay erased.",
                SECTOR_SIZE as usize - length
            )?;
        }
        output.flush()
    }

    fn execute(self, device: &mut impl Flash) -> Result<(), String> {
        // No file or progress output between erase and the last page.
        device
            .erase()
            .map_err(|e| format!("sector 0 erase failed: {e}. Keep the radio powered."))?;
        let addresses = (0..SECTOR_SIZE).step_by(XFER_CHUNK as usize);
        for (address, page) in addresses.zip(self.image.chunks(XFER_CHUNK as usize)) {
            device.program(address, page).map_err(|e| {
                format!("write failed at 0x{address:06X}: {e}. Firmware may be incomplete. Keep the radio powered.")
            })?;
        }
        Ok(())
    }
}

/// Check the raw M4 image layout from the Airspy firmware's
/// `common/{LPC4370_M4_rom_to_ram,lpc43xx_rom_to_ram}.ld`. These checks
/// catch obvious wrong files, but cannot authenticate or verify an image.
fn check_vectors(image: &[u8]) -> Result<(), String> {
    let [stack, reset, ..] = image.as_chunks::<{ size_of::<u32>() }>().0 else {
        return Err("missing firmware vector table".into());
    };
    // The stack grows down from the top of ram_local2 (72 KiB).
    let sp = u32::from_le_bytes(*stack);
    if !(RAM_ORIGIN + 1..=RAM_END).contains(&sp) || !sp.is_multiple_of(STACK_ALIGNMENT) {
        return Err("invalid Airspy firmware stack pointer".into());
    }
    check_reset_vector(u32::from_le_bytes(*reset), image.len())
}

/// Only support the raw `airspy_rom_to_ram.bin` format. The linker
/// places the vector table and code in the M4's zero-based `rom`
/// shadow. The physical `rom_flash` address 0x80000000 and the local
/// RAM address 0x10000000 are copy addresses, invalid as reset PCs.
fn check_reset_vector(entry: u32, image_len: usize) -> Result<(), String> {
    const CODE_START: usize = ROM_ORIGIN + CORE_VECTOR_BYTES;
    // Clear the Thumb bit and require a complete first halfword.
    let handler = (entry & !THUMB_BIT) as usize;
    let last_start = ROM_ORIGIN + image_len.saturating_sub(size_of::<u16>());
    if entry & THUMB_BIT == 0 || !(CODE_START..=last_start).contains(&handler) {
        return Err("invalid or missing firmware reset handler".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
