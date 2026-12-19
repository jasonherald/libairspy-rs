use super::*;
use crate::calib_cli::{CALIB_HEADER, Calib};
use crate::flash_cli::fake::{FakeFlash, Fault, image};

fn record() -> [u8; CALIB_LEN] {
    Calib {
        header: CALIB_HEADER,
        timestamp: 0x1234_5678,
        correction_ppb: -1500,
    }
    .to_le_bytes()
}

#[test]
fn invalid_lengths_never_erase() {
    for (target, size) in [
        (Target::Firmware, 0),
        (Target::Firmware, 65_537),
        (Target::Calibration, 11),
        (Target::Calibration, 13),
    ] {
        let mut flash = FakeFlash::new();
        assert!(replace(&mut flash, target, &vec![0; size]).is_err());
        assert_eq!(flash.erases, 0);
    }
}

#[test]
fn verifies_all_twelve_calibration_bytes_in_sector_two() {
    let mut flash = FakeFlash::new();
    replace(&mut flash, Target::Calibration, &record()).expect("verified");
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes, [(0x20000, 12)]);
    assert_eq!(flash.reads, flash.writes);
    assert_eq!(&flash.memory[0x20000..0x2000c], &record());
    assert!(flash.memory[..0x20000].iter().all(|&v| v == 0x55));
    assert!(flash.memory[0x2000c..].iter().all(|&v| v == 0xff));
}

#[test]
fn detects_corruption_of_header_timestamp_and_signed_correction() {
    for offset in 0..12 {
        let mut flash = FakeFlash::new();
        let at = 0x20000 + offset;
        flash.fault = Some(Fault::Corrupt(at));
        let error = replace(&mut flash, Target::Calibration, &record()).expect_err("mismatch");
        assert!(error.contains(&format!("verification mismatch at 0x{at:06X}")));
        assert!(error.contains("backup"));
        assert_eq!(flash.erases, 1);
        assert_eq!(flash.reads, [(0x20000, 12)]);
    }
}

#[test]
fn compares_after_the_final_write_and_reports_the_first_bad_byte() {
    for (at, reads) in [(25, 1), (511, 2), (512, 3)] {
        let mut flash = FakeFlash::new();
        flash.fault = Some(Fault::Corrupt(at));
        let error = replace(&mut flash, Target::Firmware, &image(513)).expect_err("mismatch");
        assert!(error.contains(&format!("mismatch at 0x{at:06X}: expected 0xA5, read 0xA4")));
        assert!(error.contains("Keep the radio powered"));
        assert_eq!(flash.erases, 1);
        assert_eq!(flash.writes, [(0, 256), (256, 256), (512, 1)]);
        assert_eq!(flash.reads, flash.writes[..reads]);
    }
}

#[test]
fn erase_and_program_failures_prevent_verification() {
    for (target, data, address) in [
        (Target::Firmware, image(513), 0),
        (Target::Calibration, record().to_vec(), 0x20000),
    ] {
        for (fault, stage, writes) in [
            (Fault::Erase, "erase", 0),
            (Fault::Write(address), "write", 1),
        ] {
            let mut flash = FakeFlash::new();
            flash.fault = Some(fault);
            let error = replace(&mut flash, target, &data).expect_err("transfer failure");
            assert!(error.contains(&format!("{stage} failed at 0x{address:06X}")));
            assert!(error.contains("backup"));
            assert_eq!(flash.erases, 1);
            assert_eq!(flash.writes.len(), writes);
            assert_eq!(flash.reads, []);
        }
    }
}

#[test]
fn short_read_or_disconnect_is_a_verification_failure_without_retry() {
    for (target, data, at) in [
        (Target::Firmware, image(513), 512),
        (Target::Calibration, record().to_vec(), 0x20000),
    ] {
        for (fault, detail) in [
            (Fault::ShortRead(at), "transfer length mismatch"),
            (Fault::Disconnect(at), "device not found"),
        ] {
            let mut flash = FakeFlash::new();
            flash.fault = Some(fault);
            let error = replace(&mut flash, target, &data).expect_err("bad read");
            assert!(error.contains(&format!("verification read failed at 0x{at:06X}")));
            assert!(error.contains(detail));
            assert!(error.contains("backup"));
            assert_eq!(flash.erases, 1);
            assert_eq!(flash.reads, flash.writes);
        }
    }
}
