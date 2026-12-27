use super::super::verified::open_candidate;
use super::{Device, Error, MockCandidate, Result, Scanned, SelectionError, UsbLocation, wire};

const SERIAL: u64 = 0x1234_5678_90ab_cdef;

/// A scan whose enumeration read no serial. The candidates sit at
/// addresses 1, 2 and so on of one bus.
pub(super) fn scan<const N: usize>(
    opened: [Result<&MockCandidate>; N],
) -> Vec<Scanned<&MockCandidate>> {
    (1..)
        .zip(opened)
        .map(|(address, opened)| (UsbLocation::new("001", address, None), opened))
        .collect()
}

fn assert_unclaimed(radios: &[&MockCandidate]) {
    for radio in radios {
        assert_eq!(radio.claims.get(), 0);
        assert_eq!(radio.transport.take_recorded().len(), 0);
    }
}

#[test]
fn zero_request_rejected_even_before_enumeration() {
    // Physical enumeration would return Unsupported in this test build.
    assert!(matches!(
        Device::open_verified(Some(0)),
        Err(SelectionError::ZeroSerial)
    ));
}

#[test]
fn no_match_does_not_fall_back_to_any_available_radio() {
    assert!(matches!(
        open_candidate(scan([]), None),
        Err(SelectionError::NoMatch)
    ));
    let other = MockCandidate::with_serial(7);
    assert!(matches!(
        open_candidate(scan([Ok(&other)]), Some(SERIAL)),
        Err(SelectionError::NoMatch)
    ));
    assert_unclaimed(&[&other]);
}

#[test]
fn single_board_is_checked_even_without_a_selector() {
    let target = MockCandidate::with_serial(SERIAL);
    let (device, serial) = open_candidate(scan([Ok(&target)]), None).expect("sole radio");
    assert_eq!(serial, SERIAL);
    assert_eq!(target.reads.get(), 1);
    assert_eq!(target.claims.get(), 1);
    let calls = target.transport.take_recorded();
    assert_eq!(
        calls.last().expect("identity").request,
        wire::BOARD_PARTID_SERIALNO_READ
    );
    drop(device);
}

#[test]
fn a_short_identity_cannot_verify_a_matching_descriptor() {
    // The final wire byte is zero. Padding the short read would falsely
    // confirm the descriptor and return a handle for maintenance.
    const TARGET: u64 = 0x1234_5678_00ab_cdef;
    let mut target = MockCandidate::with_serial(TARGET);
    let reply = target.board_reply.as_mut().expect("board identity");
    assert_eq!(reply.pop(), Some(0));
    let error = open_candidate(scan([Ok(&target)]), Some(TARGET)).expect_err("short identity");
    assert!(matches!(
        error,
        SelectionError::Identity {
            serial: TARGET,
            error: Error::TransferLengthMismatch {
                expected: wire::PARTID_SERIALNO_BYTES, actual,
            },
        } if actual == wire::PARTID_SERIALNO_BYTES - 1
    ));
    assert_eq!(target.claims.get(), 1);
}

#[test]
fn verified_maintenance_remains_available_without_an_rx_rate_table() {
    let target = MockCandidate {
        missing_rates: true,
        ..MockCandidate::with_serial(SERIAL)
    };
    let (mut device, serial) = open_candidate(scan([Ok(&target)]), Some(SERIAL)).expect("verified");
    assert_eq!(serial, SERIAL);
    assert!(matches!(
        device.try_samplerates(),
        Err(Error::InvalidSamplerateCount { count: 0 })
    ));
    let calls = target.transport.take_recorded();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].request, wire::GET_SAMPLERATES);
    assert_eq!(calls[1].request, wire::BOARD_PARTID_SERIALNO_READ);
    target.transport.script_reads(vec![Ok(vec![0x12, 0x34])]);
    let mut data = [0; 2];
    device.spiflash_read(0, &mut data).expect("backup");
    assert_eq!(data, [0x12, 0x34]);
    assert!(matches!(device.spiflash_write(0, &data), Err(Error::Busy)));
    let calls = target.transport.take_recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request, wire::SPIFLASH_READ);
    device.stop_rx().expect("explicit maintenance shutdown");
    let calls = target.transport.take_recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request, wire::RECEIVER_MODE);
    assert_eq!(calls[0].value, wire::RECEIVER_MODE_OFF);
    drop(device);
    assert_eq!(target.transport.take_recorded(), []);
}

#[test]
fn missing_rates_cannot_bypass_a_serial_mismatch() {
    let target = MockCandidate {
        missing_rates: true,
        board_reply: Some(MockCandidate::identity_bytes(SERIAL + 1)),
        ..MockCandidate::with_serial(SERIAL)
    };
    assert!(matches!(
        open_candidate(scan([Ok(&target)]), None),
        Err(SelectionError::Mismatch { .. })
    ));
}

#[test]
fn explicit_serial_claims_only_the_match_after_the_full_scan() {
    let first = MockCandidate::with_serial(1);
    let target = MockCandidate::with_serial(SERIAL);
    let last = MockCandidate::with_serial(2);
    let radios = scan([Ok(&first), Ok(&target), Ok(&last)]);
    let (_device, serial) = open_candidate(radios, Some(SERIAL)).expect("unique serial");
    assert_eq!(serial, SERIAL);
    assert_eq!(target.claims.get(), 1);
    assert_eq!(last.reads.get(), 1);
    assert_unclaimed(&[&first, &last]);
}

#[test]
fn two_radios_or_a_duplicate_match_cannot_be_claimed() {
    let first = MockCandidate::with_serial(SERIAL);
    let other = MockCandidate::with_serial(1);
    let duplicate = MockCandidate::with_serial(SERIAL);
    assert!(matches!(
        open_candidate(scan([Ok(&first), Ok(&other)]), None),
        Err(SelectionError::Ambiguous)
    ));
    assert!(matches!(
        open_candidate(scan([Ok(&first), Ok(&other), Ok(&duplicate)]), Some(SERIAL)),
        Err(SelectionError::Ambiguous)
    ));
    assert_unclaimed(&[&first, &other, &duplicate]);
}

#[test]
fn a_failed_open_can_hide_a_duplicate_even_after_a_match() {
    let target = MockCandidate::with_serial(SERIAL);
    for requested in [None, Some(SERIAL)] {
        assert!(matches!(
            open_candidate(scan([Ok(&target), Err(Error::Busy)]), requested),
            Err(SelectionError::Open {
                error: Error::Busy,
                ..
            })
        ));
    }
    assert_unclaimed(&[&target]);
}

#[test]
fn unusable_descriptors_never_turn_into_an_implicit_match() {
    let target = MockCandidate::with_serial(SERIAL);
    for descriptor in [
        None,
        Some("AIRSPY SN:0000000000000000"),
        Some("AIRSPY SN:12345"),
        Some("AIRSPY SN:0000000000000001X"),
        Some("AIRSPY SN:000000000000012Z"),
        Some("AIRSPY SN:+000000000000001"),
        Some("XXXXXXXXXX0000000000000001"),
    ] {
        let unknown = MockCandidate {
            descriptor: descriptor.map(super::serial::usb_string),
            ..MockCandidate::default()
        };
        assert!(matches!(
            open_candidate(scan([Ok(&unknown)]), None),
            Err(SelectionError::UnusableSerial { .. })
        ));
        assert!(matches!(
            open_candidate(scan([Ok(&target), Ok(&unknown)]), Some(SERIAL)),
            Err(SelectionError::UnusableSerial { .. })
        ));
        assert_unclaimed(&[&target, &unknown]);
    }
}

#[test]
fn a_trailing_half_code_unit_never_identifies_a_board() {
    let target = MockCandidate::with_serial(SERIAL);
    let mut raw = super::serial::usb_string("AIRSPY SN:1234567890ABCDEF");
    raw.push(0);
    raw[0] = 55;
    let invalid = MockCandidate {
        descriptor: Some(raw),
        ..MockCandidate::default()
    };
    // The invalid response would match SERIAL if the extra byte were lost.
    assert_eq!(super::list_serials([Ok(&invalid), Ok(&target)]), [SERIAL]);
    assert!(matches!(
        Device::open_matching([Ok(&invalid)], Some(SERIAL)),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        open_candidate(scan([Ok(&target), Ok(&invalid)]), Some(SERIAL)),
        Err(SelectionError::UnusableSerial { .. })
    ));
    assert_unclaimed(&[&target, &invalid]);
}

#[test]
fn busy_target_never_falls_through_to_another_board() {
    let busy = MockCandidate {
        busy: true,
        ..MockCandidate::with_serial(SERIAL)
    };
    let other = MockCandidate::with_serial(1);
    assert!(matches!(
        open_candidate(scan([Ok(&busy), Ok(&other)]), Some(SERIAL)),
        Err(SelectionError::Claim {
            serial: SERIAL,
            error: Error::Busy,
        })
    ));
    assert_eq!(busy.claims.get(), 1);
    assert_unclaimed(&[&other]);
}

#[test]
fn unreadable_or_mismatched_board_identity_blocks_flash_commands() {
    for board_serial in [None, Some(0), Some(SERIAL + 1)] {
        let target = MockCandidate {
            board_reply: board_serial.map(MockCandidate::identity_bytes),
            ..MockCandidate::with_serial(SERIAL)
        };
        let error = open_candidate(scan([Ok(&target)]), None).expect_err("unverified board");
        match board_serial {
            None => assert!(matches!(
                error,
                SelectionError::Identity {
                    serial: SERIAL,
                    error: Error::Transfer(_),
                }
            )),
            Some(actual) => assert!(matches!(error,
                SelectionError::Mismatch { descriptor: SERIAL, board } if board == actual
            )),
        }
        let calls = target.transport.take_recorded();
        assert!(
            calls
                .iter()
                .any(|call| call.request == wire::BOARD_PARTID_SERIALNO_READ)
        );
        assert!(!calls.iter().any(|call| matches!(
            call.request,
            wire::SPIFLASH_ERASE | wire::SPIFLASH_ERASE_SECTOR | wire::SPIFLASH_WRITE
        )));
    }
}
