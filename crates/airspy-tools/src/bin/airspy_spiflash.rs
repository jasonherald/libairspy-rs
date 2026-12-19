//! Read SPI flash or replace the firmware in sector zero.

use std::io::Write;
use std::process::ExitCode;

use airspy_tools::flash_args::flash_command;
use airspy_tools::flash_cli::{
    FlashRangeError, open_flash_reader, transfer_chunks, validate_range, write_firmware,
};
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
    let matches = flash_command().get_matches();
    run(
        &matches,
        |path, address, length| {
            airspy_tools::reset_sigpipe();
            let device = open_flash_reader(&matches).ok_or(())?;
            read_flash(&device, path, address, length)
        },
        || write_firmware(&matches),
        &mut std::io::stderr(),
    )
}

fn run(
    matches: &clap::ArgMatches,
    read: impl FnOnce(&str, u32, u32) -> Result<(), ()>,
    write: impl FnOnce() -> Result<(), String>,
    errors: &mut impl Write,
) -> ExitCode {
    let Some(path) = matches.get_one::<String>("read") else {
        return match write() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = writeln!(errors, "Firmware update failed: {error}");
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
    match read(path, address, length) {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_can_reach_the_last_flash_byte_without_entering_the_writer() {
        let matches = flash_command()
            .try_get_matches_from(["t", "-r", "dump", "-a", "0xfffff", "-l", "1"])
            .expect("parse read");
        let result = run(
            &matches,
            |path, address, length| {
                assert_eq!((path, address, length), ("dump", 0xfffff, 1));
                Ok(())
            },
            || Err("unexpected write".into()),
            &mut Vec::new(),
        );
        assert_eq!(result, ExitCode::SUCCESS);
    }

    #[test]
    fn invalid_reads_reach_neither_device_operation() {
        for length in ["0", "2"] {
            let matches = flash_command()
                .try_get_matches_from(["t", "-r", "dump", "-a", "0xfffff", "-l", length])
                .expect("parse read");
            assert_eq!(
                run(&matches, |_, _, _| Ok(()), || Ok(()), &mut Vec::new()),
                ExitCode::FAILURE
            );
        }
    }

    #[test]
    fn confirmed_write_propagates_the_firmware_result() {
        let matches = flash_command()
            .try_get_matches_from(["t", "-w", "fw.bin", "--force"])
            .expect("parse write");
        assert_eq!(
            run(&matches, |_, _, _| Err(()), || Ok(()), &mut Vec::new()),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run(
                &matches,
                |_, _, _| Ok(()),
                || Err("rejected".into()),
                &mut std::io::Cursor::new([0_u8; 0])
            ),
            ExitCode::FAILURE
        );
    }
}
