use super::*;
use crate::calib_cli::{CALIB_HEADER, Calib};
use crate::flash_cli::fake::{
    FakeFlash, Fault, IMAGE_LEN, IMAGE_TRANSFERS, PAGE, RECORD, RECORD_ADDRESS, RECORD_LEN,
    RECORD_TRANSFER, SECTOR, image,
};
use libairspy_rs::{Error, ErrorKind, TransferError};

const FIRMWARE_ADVICE: &str = "Firmware may be incomplete. Keep the radio powered. Check the image and backup before retrying.";
const CALIBRATION_ADVICE: &str = "Calibration may be incomplete. The previous record was printed before the erase. Read the record with -r before retrying.";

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
        (Target::Firmware, SECTOR + 1),
        (Target::Calibration, RECORD_LEN - 1),
        (Target::Calibration, RECORD_LEN + 1),
    ] {
        let mut flash = FakeFlash::new();
        assert!(replace(flash.open(), target, &vec![0; size], || Ok(())).is_err());
        assert_eq!(flash.off_attempts, 0);
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.erases, 0);
    }
}

#[test]
fn receiver_off_failure_prevents_either_erase() {
    for (target, data) in [
        (Target::Firmware, image(IMAGE_LEN)),
        (Target::Calibration, record().to_vec()),
    ] {
        let mut flash = FakeFlash::new();
        flash.fault = Some(Fault::ReceiverOff);
        let error = replace(flash.open(), target, &data, || Ok(())).expect_err("OFF failed");
        assert!(error.contains("cannot confirm receiver OFF"));
        assert_eq!(flash.off_attempts, 1);
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.erases, 0);
        assert_eq!(flash.writes, []);
        assert_eq!(flash.reads, []);
    }
}

#[test]
fn verifies_all_twelve_calibration_bytes_in_sector_two() {
    let mut flash = FakeFlash::new();
    replace(flash.open(), Target::Calibration, &record(), || Ok(())).expect("verified");
    assert_eq!(flash.off_attempts, 1);
    assert_eq!(flash.releases, 1);
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes, [RECORD_TRANSFER]);
    assert_eq!(flash.reads, flash.writes);
    assert_eq!(&flash.memory[RECORD], &record());
    assert!(flash.memory[..RECORD.start].iter().all(|&v| v == 0x55));
    assert!(flash.memory[RECORD.end..].iter().all(|&v| v == 0xff));
}

#[test]
fn detects_corruption_of_header_timestamp_and_signed_correction() {
    for at in RECORD {
        let mut flash = FakeFlash::new();
        flash.fault = Some(Fault::Corrupt(at));
        let error =
            replace(flash.open(), Target::Calibration, &record(), || Ok(())).expect_err("mismatch");
        assert!(error.contains(&format!("verification mismatch at 0x{at:06X}")));
        assert_eq!(flash.releases, 1);
        assert!(error.ends_with(CALIBRATION_ADVICE), "{error}");
        assert_eq!(flash.erases, 1);
        assert_eq!(flash.reads, [RECORD_TRANSFER]);
    }
}

#[test]
fn compares_after_the_final_write_and_reports_the_first_bad_byte() {
    for (at, reads) in [(25, 1), (IMAGE_LEN - 2, 2), (IMAGE_LEN - 1, 3)] {
        let mut flash = FakeFlash::new();
        flash.fault = Some(Fault::Corrupt(at));
        let error = replace(flash.open(), Target::Firmware, &image(IMAGE_LEN), || Ok(()))
            .expect_err("mismatch");
        assert!(error.contains(&format!("mismatch at 0x{at:06X}: expected 0xA5, read 0xA4")));
        assert!(error.contains("Keep the radio powered"));
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.erases, 1);
        assert_eq!(flash.writes, IMAGE_TRANSFERS);
        assert_eq!(flash.reads, flash.writes[..reads]);
    }
}

#[test]
fn erase_and_program_failures_prevent_verification() {
    for (target, data, address, advice) in [
        (Target::Firmware, image(IMAGE_LEN), 0, FIRMWARE_ADVICE),
        (
            Target::Calibration,
            record().to_vec(),
            RECORD_ADDRESS,
            CALIBRATION_ADVICE,
        ),
    ] {
        for (fault, stage, writes) in [
            (Fault::Erase, "erase", 0),
            (Fault::Write(address), "write", 1),
        ] {
            let mut flash = FakeFlash::new();
            flash.fault = Some(fault);
            let error =
                replace(flash.open(), target, &data, || Ok(())).expect_err("transfer failure");
            assert!(error.contains(&format!("{stage} failed at 0x{address:06X}")));
            assert_eq!(flash.off_attempts, 1);
            assert_eq!(flash.releases, 1);
            assert!(error.ends_with(advice), "{error}");
            assert_eq!(flash.erases, 1);
            assert_eq!(flash.writes.len(), writes);
            assert_eq!(flash.reads, []);
        }
    }
}

#[test]
fn a_write_that_gets_no_answer_reports_the_address_and_the_recovery_advice() {
    let timeout = Error::Transfer(TransferError::Cancelled);
    for (target, data, address, advice) in [
        (Target::Firmware, image(IMAGE_LEN), 0, FIRMWARE_ADVICE),
        (
            Target::Calibration,
            record().to_vec(),
            RECORD_ADDRESS,
            CALIBRATION_ADVICE,
        ),
    ] {
        let mut flash = FakeFlash::new();
        flash.fault = Some(Fault::WriteTimeout(address));
        let error = replace(flash.open(), target, &data, || Ok(())).expect_err("no answer");
        assert_eq!(
            error,
            format!("write failed at 0x{address:06X}: {timeout}. {advice}")
        );
        assert_eq!(timeout.kind(), ErrorKind::TimedOut);
        // The erase is never repeated, and neither is the write.
        assert_eq!(flash.erases, 1);
        assert_eq!(flash.writes.len(), 1);
        assert_eq!(flash.reads, []);
    }
}

#[test]
fn short_read_or_disconnect_is_a_verification_failure_without_retry() {
    for (target, data, at, advice) in [
        (
            Target::Firmware,
            image(IMAGE_LEN),
            2 * PAGE,
            FIRMWARE_ADVICE,
        ),
        (
            Target::Calibration,
            record().to_vec(),
            RECORD_ADDRESS,
            CALIBRATION_ADVICE,
        ),
    ] {
        for (fault, detail) in [
            (Fault::ShortRead(at), "transfer length mismatch"),
            (Fault::Disconnect(at), "device not found"),
        ] {
            let mut flash = FakeFlash::new();
            flash.fault = Some(fault);
            let error = replace(flash.open(), target, &data, || Ok(())).expect_err("bad read");
            assert!(error.contains(&format!("verification read failed at 0x{at:06X}")));
            assert!(error.contains(detail));
            assert_eq!(flash.off_attempts, 1);
            assert_eq!(flash.releases, 1);
            assert!(error.ends_with(advice), "{error}");
            assert_eq!(flash.erases, 1);
            assert_eq!(flash.reads, flash.writes);
        }
    }
}

#[test]
fn protection_failure_stops_before_erase() {
    for (target, data) in [
        (Target::Firmware, image(IMAGE_LEN)),
        (Target::Calibration, record().to_vec()),
    ] {
        let mut flash = FakeFlash::new();
        let error = replace(flash.open(), target, &data, || Err("no handler".into()))
            .expect_err("protection failed");
        assert_eq!(error, "no handler");
        assert_eq!(flash.off_attempts, 1);
        assert_eq!(flash.releases, 1);
        assert_eq!(flash.erases, 0);
        assert_eq!(flash.writes, []);
    }
}
