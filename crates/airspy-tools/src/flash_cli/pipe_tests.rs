//! Exercise real pipes on every platform, without changing signal
//! dispositions in the test runner. Signal tests use separate processes.

#[cfg(target_os = "linux")]
mod linux;

use std::io::{self, Write};

use super::fake::{FakeFlash, IMAGE_LEN, IMAGE_TRANSFERS, RECORD_TRANSFER, Step, image};
use super::program::Target;
use super::{calibration, firmware};

fn run_writer(
    device: &mut FakeFlash,
    target: Target,
    output: &mut impl Write,
    protect: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let result = if target == Target::Firmware {
        firmware::update(
            0,
            IMAGE_LEN as u64,
            image(IMAGE_LEN).as_slice(),
            None,
            |_| Ok((device.open(), 42)),
            output,
            protect,
        )
    } else {
        let args = crate::calib_args::calib_command()
            .try_get_matches_from(["t", "-w", "-1500", "--force"])
            .expect("calibration");
        calibration::write_from_args(&args, |_| Ok((device.open(), 42)), output, protect)
    };
    assert_eq!(device.releases, 1);
    result
}

fn assert_complete(flash: &FakeFlash, target: Target) {
    assert_eq!(flash.erases, 1);
    if target == Target::Firmware {
        assert_eq!(flash.writes, IMAGE_TRANSFERS);
    } else {
        assert_eq!(flash.writes, [RECORD_TRANSFER]);
    }
    assert_eq!(flash.reads, flash.writes);
}

#[test]
fn writers_handle_closed_pipes_and_interrupts() {
    // Keep the real pipe tests sequential with process creation. A
    // concurrent fork could briefly hold a reader open until exec.
    #[cfg(target_os = "linux")]
    linux::run_subprocess_cases();
    closed_plan_pipe_stops_both_writers_before_erase();
    closing_pipe_during_update_does_not_prevent_readback();
}

fn closed_plan_pipe_stops_both_writers_before_erase() {
    for target in [Target::Firmware, Target::Calibration] {
        let mut flash = FakeFlash::new();
        let (reader, mut output) = io::pipe().expect("pipe");
        drop(reader);
        let error =
            run_writer(&mut flash, target, &mut output, || Ok(())).expect_err("closed pipe");
        assert!(error.contains("cannot display"));
        assert_eq!(flash.erases, 0);
    }
}

fn closing_pipe_during_update_does_not_prevent_readback() {
    for target in [Target::Firmware, Target::Calibration] {
        let mut flash = FakeFlash::new();
        let (reader, mut output) = io::pipe().expect("pipe");
        let mut reader = Some(reader);
        flash.on_step = Box::new(move |step| {
            if matches!(
                step,
                Step::Erased(Target::Calibration) | Step::Programmed(0)
            ) {
                drop(reader.take());
            }
        });
        run_writer(&mut flash, target, &mut output, || Ok(())).expect("verified");
        assert!(output.write_all(b"probe").is_err(), "pipe must be closed");
        assert_complete(&flash, target);
    }
}
