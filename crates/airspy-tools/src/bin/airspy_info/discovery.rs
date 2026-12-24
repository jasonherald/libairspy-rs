//! Keep the interfaces claimed until discovery has finished.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::output;
use libairspy_rs::Error;

/// `AIRSPY_MAX_DEVICE` in `airspy_info.c`.
const MAX_DEVICES: usize = 32;

pub(super) fn open_devices<D>(
    serial: Option<u64>,
    mut open: impl FnMut(Option<u64>) -> libairspy_rs::Result<D>,
    errors: &mut impl Write,
) -> io::Result<(Vec<D>, ExitCode)> {
    // A successful exact open has already ruled out a second match.
    // Reopening it while we own the claim would report our own busy radio.
    let limit = match serial {
        None | Some(0) => MAX_DEVICES,
        Some(_) => 1,
    };
    // Hold each claim while scanning so the next open finds another board.
    // NotFound is normal exhaustion only after at least one successful open.
    let mut devices = Vec::new();
    for board in 1..=limit {
        match open(serial) {
            Ok(device) => devices.push(device),
            Err(Error::NotFound) if !devices.is_empty() => break,
            Err(error) => {
                output::device_error(errors, &format!("airspy_open() board {board}"), &error)?;
                return Ok((devices, ExitCode::FAILURE));
            }
        }
    }
    Ok((devices, ExitCode::SUCCESS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inventory_limit_does_not_require_an_extra_open() {
        let mut replies = std::iter::repeat_n(Ok(()), MAX_DEVICES);
        let mut errors = Vec::new();
        let (devices, status) = open_devices(
            None,
            |_| replies.next().expect("extra discovery attempt"),
            &mut errors,
        )
        .expect("scan");
        assert_eq!(status, ExitCode::SUCCESS);
        assert_eq!(devices.len(), MAX_DEVICES);
        assert_eq!(errors, []);
    }
}
