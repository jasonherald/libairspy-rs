//! Keep the interfaces claimed until discovery has finished.

use std::io::{self, Write};
use std::process::ExitCode;

use airspy_tools::output;
use libairspy_rs::Error;

/// `AIRSPY_MAX_DEVICE` in `airspy_info.c`.
const MAX_DEVICES: usize = 32;

// Start discovery only once, after the output header succeeds. A fresh
// scan per board would encounter the claims held by this very inventory.
pub(super) fn inventory_opener<D, I: Iterator<Item = D>>(
    mut available: impl FnMut() -> libairspy_rs::Result<I>,
    by_serial: impl Fn(u64) -> libairspy_rs::Result<D>,
) -> impl FnMut(Option<u64>) -> libairspy_rs::Result<D> {
    let mut scan = None;
    move |serial| {
        if let Some(number) = serial.filter(|&number| number != 0) {
            return by_serial(number);
        }
        let devices = match &mut scan {
            Some(devices) => devices,
            None => scan.insert(available()?),
        };
        devices.next().ok_or(Error::NotFound)
    }
}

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
    fn inventory_starts_one_scan_unless_a_specific_radio_was_requested() {
        for serial in [None, Some(0), Some(42)] {
            let mut scans = 0;
            let open = inventory_opener(
                || {
                    scans += 1;
                    Ok([7, 8].into_iter())
                },
                Ok,
            );
            let mut errors = Vec::new();
            let (devices, status) = open_devices(serial, open, &mut errors).expect("inventory");
            if serial == Some(42) {
                assert_eq!(scans, 0);
                assert_eq!(devices, [42]);
            } else {
                assert_eq!(scans, 1);
                assert_eq!(devices, [7, 8]);
            }
            assert_eq!(status, ExitCode::SUCCESS);
            assert_eq!(errors, []);
        }
    }

    #[test]
    fn a_busy_inventory_reports_the_initial_failure() {
        let open = inventory_opener(|| Err::<std::iter::Empty<u64>, _>(Error::Busy), Ok);
        let mut errors = Vec::new();
        let (devices, status) = open_devices(None, open, &mut errors).expect("inventory");
        assert_eq!(devices, []);
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(
            errors,
            b"airspy_open() board 1 failed: AIRSPY_ERROR_BUSY (-6)\n"
        );
    }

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
