//! Read SPI flash or replace the firmware in sector zero.

use std::io::Write;
use std::process::ExitCode;

use airspy_tools::flash_args::flash_command;
use airspy_tools::flash_cli::{FlashRangeError, transfer_chunks, validate_range, write_firmware};
use airspy_tools::gpio_cli::open_from_matches;
use libairspy_rs::Device;

/// Print a range error with C's stderr messages.
fn print_range_error(error: FlashRangeError, address: u32, length: u64) {
    match error {
        FlashRangeError::ZeroLength => eprintln!("Requested transfer of zero bytes."),
        FlashRangeError::ExceedsFlash => {
            eprintln!("Request exceeds size of flash memory.");
            eprintln!("address=0x{address:08X} size={length} Bytes.");
        }
    }
}

/// The read path: chunked `airspy_spiflash_read` into a buffer, then
/// one file write, exactly as C stages it.
fn read_flash(device: &Device, path: &str, address: u32, length: u32) -> Result<(), ()> {
    let Ok(mut file) = std::fs::File::create(path) else {
        // C: fopen("wb") failure prints to stdout.
        println!("Error to open file {path}");
        return Err(());
    };
    let mut data = vec![0u8; length as usize];
    let mut offset = 0usize;
    for (chunk_address, xfer_len) in transfer_chunks(address, length) {
        println!("Reading {xfer_len} bytes from 0x{chunk_address:06x}.");
        let end = offset + usize::from(xfer_len);
        if let Err(err) = device.spiflash_read(chunk_address, &mut data[offset..end]) {
            eprintln!(
                "airspy_spiflash_read() failed: {} ({})",
                err.name(),
                err.code()
            );
            return Err(());
        }
        offset = end;
    }
    if file.write_all(&data).is_err() {
        eprintln!("Failed write to file (wrote 0 bytes).");
        return Err(());
    }
    Ok(())
}

fn main() -> ExitCode {
    airspy_tools::reset_sigpipe();
    let matches = flash_command().get_matches();
    let Some(path) = matches.get_one::<String>("read") else {
        return match write_firmware(&matches) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Firmware update failed: {error}");
                ExitCode::FAILURE
            }
        };
    };

    let address = matches.get_one::<u32>("address").copied().unwrap_or(0);
    let length = matches.get_one::<u32>("length").copied().unwrap_or(0);
    if let Err(error) = validate_range(address, length) {
        print_range_error(error, address, u64::from(length));
        return ExitCode::FAILURE;
    }
    let Some(device) = open_from_matches(&matches) else {
        return ExitCode::FAILURE;
    };
    match read_flash(&device, path, address, length) {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}
