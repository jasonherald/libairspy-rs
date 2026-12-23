use super::*;
use crate::flash_cli::fake::{FakeFlash, FakeHandle, Fault, PAGE, SECTOR, image};
use libairspy_rs::Error;

const SERIAL: u64 = 0x1234_5678_90AB_CDEF;

fn assert_rejected(address: u32, size: u64, input: impl Read) {
    let mut flash = FakeFlash::new();
    let mut opens = 0;
    let result = update(
        address,
        size,
        input,
        None,
        |_| {
            opens += 1;
            Ok((flash.open(), SERIAL))
        },
        &mut Vec::new(),
        || Ok(()),
    );
    assert!(result.is_err());
    assert_eq!(opens, 0);
    assert_eq!(flash.releases, 0);
    assert_eq!(flash.erases, 0);
    assert_eq!(flash.writes, []);
}

#[test]
fn unconfirmed_firmware_never_opens_the_device_even_without_clap_validation() {
    let matches = crate::flash_cli::fake::unconfirmed_write(
        crate::flash_args::flash_command(),
        "firmware.bin",
    );
    let mut flash = FakeFlash::new();
    let mut out = Vec::new();
    let result = write_from_args(
        &matches,
        |_| Ok((flash.open(), SERIAL)),
        &mut out,
        || unreachable!("protected an unconfirmed erase"),
    );
    assert_eq!(
        result.expect_err("unconfirmed write"),
        "firmware replacement requires --force"
    );
    assert_eq!(flash.releases, 0);
    assert_eq!(flash.erases, 0);
    assert_eq!(flash.writes, []);
    assert_eq!(out, []);
}

#[test]
fn parsed_write_options_reach_the_plan_before_open() {
    let mut fixture = tempfile::NamedTempFile::new().expect("new fixture");
    let data = image(512);
    fixture.write_all(&data).expect("fixture");
    let mut flash = FakeFlash::new();
    let mut opens = 0;
    let mut run = |address: &str, serial: &str| {
        let matches = crate::flash_args::flash_command()
            .try_get_matches_from([
                "t",
                "-w",
                fixture.path().to_str().expect("path"),
                "--force",
                "-a",
                address,
                "-s",
                serial,
            ])
            .expect("parse write");
        write_from_args(
            &matches,
            |requested| {
                opens += 1;
                if requested != Some(SERIAL) {
                    return Err(SelectionError::NoMatch);
                }
                Ok((flash.open(), SERIAL))
            },
            &mut Vec::new(),
            || Ok(()),
        )
    };
    let offset = run("0x10000", "0x1234567890abcdef");
    let wrong_board = run("0", "0x1234");
    let valid = run("0", "0x1234567890abcdef");
    assert!(offset.is_err());
    assert!(wrong_board.is_err());
    valid.expect("replace firmware");
    assert_eq!(opens, 2);
    assert_eq!(flash.releases, 1);
    assert_eq!(flash.erases, 1);
    assert_eq!(&flash.memory[..512], data.as_slice());
}

#[test]
fn reject_missing_and_non_regular_inputs_before_open() {
    let dir = tempfile::tempdir().expect("fixture directory");
    for path in [dir.path().to_owned(), dir.path().join("missing.bin")] {
        let matches = crate::flash_args::flash_command()
            .try_get_matches_from(["t", "-w", path.to_str().expect("path"), "--force"])
            .expect("parse write");
        let mut flash = FakeFlash::new();
        let mut opened = false;
        let result = write_from_args(
            &matches,
            |_| {
                opened = true;
                Ok((flash.open(), SERIAL))
            },
            &mut Vec::new(),
            || Ok(()),
        );
        assert!(result.is_err());
        assert!(!opened);
        assert_eq!(flash.erases, 0);
    }
}

#[test]
fn reject_offsets_and_sizes_before_open() {
    let data = image(512);
    for address in [1, 256, 0xffff, 0x1_0000, 0xf_0000, u32::MAX] {
        assert_rejected(address, 512, data.as_slice());
    }
    assert_rejected(0, 0, std::io::empty());
    assert_rejected(0, 65_537, image(65_537).as_slice());
    assert_rejected(0, 0x10_0000, image(0x10_0000).as_slice());
    assert_rejected(0, 0x1_0000_0200, data.as_slice());
    assert_rejected(0, u64::MAX, data.as_slice());
}

#[test]
fn reject_changed_length_or_read_failure_before_open() {
    struct FailedRead;
    impl Read for FailedRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("failed read"))
        }
    }
    let data = image(512);
    assert_rejected(0, 513, data.as_slice());
    assert_rejected(0, 511, data.as_slice());
    assert_rejected(0, 512, std::io::repeat(0));
    assert_rejected(0, 512, FailedRead);
}

#[test]
fn reject_missing_or_implausible_vectors_before_open() {
    assert_rejected(0, 1, &[0xff][..]);
    assert_rejected(0, 512, &[0xff; 512][..]);
    for stack in [0x1008_0000_u32, 0x1009_1fe4, 0x1009_2008] {
        let mut data = image(512);
        data[..4].copy_from_slice(&stack.to_le_bytes());
        assert_rejected(0, 512, data.as_slice());
    }
    let mut data = image(512);
    for reset in [0x80_u32, 0x1, 0x201, u32::MAX] {
        data[4..8].copy_from_slice(&reset.to_le_bytes());
        assert_rejected(0, 512, data.as_slice());
    }
    // A Thumb instruction at offset 128 needs at least two bytes.
    assert_rejected(0, 129, &image(512)[..129]);
}

#[test]
fn reset_handler_must_fit_in_the_zero_based_m4_rom_shadow() {
    // rc10-6 links the reset handler at 0x13a8 in the shadow region.
    assert!(check_reset_vector(0x13a9, 21_556).is_ok());
    for entry in [0x8000_13a9, 0x1000_13a9, 0x13a8, 0x3f] {
        assert!(check_reset_vector(entry, 21_556).is_err());
    }
    assert!(check_reset_vector(0x13a9, 0x13a9).is_err());
    assert!(check_reset_vector(0x13a9, 0x13aa).is_ok());
    assert!(check_reset_vector(0xffff, SECTOR).is_ok());
    assert!(check_reset_vector(0x1_0001, SECTOR).is_err());
}

#[test]
fn target_selection_errors_stop_before_firmware_erase() {
    for error in [
        SelectionError::ZeroSerial,
        SelectionError::NoMatch,
        SelectionError::Unidentified,
        SelectionError::Ambiguous,
        SelectionError::Device(Error::Busy),
        SelectionError::Mismatch {
            descriptor: SERIAL,
            board: SERIAL + 1,
        },
    ] {
        let mut output = Vec::new();
        let result = update::<FakeHandle<'_>>(
            0,
            512,
            image(512).as_slice(),
            None,
            |requested| {
                assert_eq!(requested, None);
                Err(error)
            },
            &mut output,
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(output, []);
    }
}

#[test]
fn failure_to_flush_plan_prevents_erase() {
    struct BrokenOutput;
    impl Write for BrokenOutput {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    let mut flash = FakeFlash::new();
    let result = update(
        0,
        512,
        image(512).as_slice(),
        None,
        |_| Ok((flash.open(), SERIAL)),
        &mut BrokenOutput,
        || Ok(()),
    );
    assert!(result.is_err());
    assert_eq!(flash.releases, 1);
    assert_eq!(flash.off_attempts, 0);
    assert_eq!(flash.erases, 0);
    assert_eq!(flash.writes, []);
}

#[test]
fn release_sized_image_programs_exact_pages_and_leaves_erased_tail() {
    let mut flash = FakeFlash::new();
    let mut output = Vec::new();
    let mut data = image(21_556);
    data[4..8].copy_from_slice(&0x13a9_u32.to_le_bytes());
    data[21_555] = 0x42;
    update(
        0,
        21_556,
        data.as_slice(),
        Some(SERIAL),
        |_| Ok((flash.open(), SERIAL)),
        &mut output,
        || Ok(()),
    )
    .expect("update");
    let status = String::from_utf8(output).expect("status");
    assert!(status.contains("Target Airspy serial 0x1234567890ABCDEF"));
    assert!(status.contains("Erase   0x000000..=0x00FFFF (65536 bytes)"));
    assert!(status.contains("Program 0x000000..=0x005433 (21556 bytes)"));
    assert!(status.contains("43980 bytes in sector 0 will stay erased"));
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes.len(), 85);
    assert_eq!(flash.writes.last(), Some(&(21_504, 52)));
    assert_eq!(flash.reads, flash.writes);
    assert_eq!(&flash.memory[..data.len()], data.as_slice());
    assert!(flash.memory[data.len()..SECTOR].iter().all(|&b| b == 0xff));
    assert!(flash.memory[SECTOR..].iter().all(|&b| b == 0x55));
}

#[test]
fn sector_sized_image_ends_at_last_byte_of_sector_zero() {
    let mut flash = FakeFlash::new();
    let mut output = Vec::new();
    let data = image(SECTOR);
    update(
        0,
        65_536,
        data.as_slice(),
        None,
        |_| Ok((flash.open(), SERIAL)),
        &mut output,
        || Ok(()),
    )
    .expect("update");
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes.len(), SECTOR / PAGE as usize);
    assert_eq!(flash.writes.last(), Some(&(0xff00, PAGE as usize)));
    assert_eq!(flash.reads, flash.writes);
    assert_eq!(&flash.memory[..SECTOR], data.as_slice());
    assert!(flash.memory[SECTOR..].iter().all(|&b| b == 0x55));
    assert!(
        !String::from_utf8(output)
            .expect("status")
            .contains("remaining")
    );
}

#[test]
fn erase_failure_blocks_programming_and_failed_page_stops_the_update() {
    let mut flash = FakeFlash::new();
    flash.fault = Some(Fault::Erase);
    let data = image(768);
    assert!(
        update(
            0,
            768,
            data.as_slice(),
            None,
            |_| Ok((flash.open(), SERIAL)),
            &mut Vec::new(),
            || Ok(()),
        )
        .is_err()
    );
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes, []);

    let mut flash = FakeFlash::new();
    flash.fault = Some(Fault::Write(PAGE));
    let error = update(
        0,
        768,
        data.as_slice(),
        None,
        |_| Ok((flash.open(), SERIAL)),
        &mut Vec::new(),
        || Ok(()),
    )
    .expect_err("write");
    assert_eq!(flash.releases, 1);
    assert!(error.contains("0x000100"));
    assert_eq!(flash.erases, 1);
    assert_eq!(flash.writes, [(0, PAGE as usize), (PAGE, PAGE as usize)]);
}
