//! What a failed verified open says about its stage and its radio.

use super::super::verified::open_candidate;
use super::selection::scan;
use super::{Device, Error, MockCandidate, RadioRole, SelectionError, UsbLocation};
use crate::ErrorKind;
use nusb::transfer::TransferError;

const SERIAL: u64 = 0x1234_5678_90ab_cdef;
const OTHER: u64 = 7;

fn at(address: u8, serial: Option<u64>) -> UsbLocation {
    UsbLocation::new("003", address, serial)
}

#[test]
fn a_failed_scan_concerns_no_single_radio() {
    // Physical enumeration returns Unsupported in this test build.
    for requested in [None, Some(SERIAL)] {
        assert!(matches!(
            Device::open_verified(requested),
            Err(SelectionError::Scan(Error::Unsupported))
        ));
    }
}

#[test]
fn the_requested_radio_that_cannot_be_opened_is_named() {
    let radio = at(12, Some(SERIAL));
    let unopened = [(radio.clone(), Err::<&MockCandidate, _>(Error::Busy))];
    let error = open_candidate(unopened, Some(SERIAL)).expect_err("unopened");
    assert!(matches!(
        error,
        SelectionError::Open { radio: named, role: RadioRole::Requested, error: Error::Busy }
            if named == radio
    ));
}

#[test]
fn another_radio_that_cannot_be_opened_is_named_and_blocks_the_target() {
    let target = MockCandidate::with_serial(SERIAL);
    let other = at(13, Some(OTHER));
    for unopened_first in [false, true] {
        let mut radios = vec![
            (at(12, Some(SERIAL)), Ok(&target)),
            (other.clone(), Err(Error::Busy)),
        ];
        if unopened_first {
            radios.reverse();
        }
        let error = open_candidate(radios, Some(SERIAL)).expect_err("unopened");
        assert!(matches!(
            error,
            SelectionError::Open { radio: named, role: RadioRole::Other, error: Error::Busy }
                if named == other
        ));
        assert_eq!(target.claims.get(), 0);
    }
}

#[test]
fn an_unopened_radio_without_a_known_serial_or_a_request_has_an_unknown_role() {
    let cases = [
        // Enumeration read no serial, so this could be the requested radio.
        (at(12, None), Some(SERIAL)),
        // Nothing was requested, so there is nothing to compare with.
        (at(12, Some(SERIAL)), None),
    ];
    for (radio, requested) in cases {
        let unopened = [(radio.clone(), Err::<&MockCandidate, _>(Error::Busy))];
        let error = open_candidate(unopened, requested).expect_err("unopened");
        assert!(matches!(
            error,
            SelectionError::Open { radio: named, role: RadioRole::Unknown, .. } if named == radio
        ));
    }
}

#[test]
fn a_radio_with_an_unusable_serial_is_named() {
    let target = MockCandidate::with_serial(SERIAL);
    let unknown = MockCandidate::default();
    let cases = [
        (at(13, Some(OTHER)), RadioRole::Other),
        (at(13, Some(SERIAL)), RadioRole::Requested),
        (at(13, None), RadioRole::Unknown),
    ];
    for (radio, expected) in cases {
        let radios = [(at(12, None), Ok(&target)), (radio.clone(), Ok(&unknown))];
        let error = open_candidate(radios, Some(SERIAL)).expect_err("unidentified");
        assert!(matches!(
            error,
            SelectionError::UnusableSerial { radio: named, role } if named == radio && role == expected
        ));
        assert_eq!(target.claims.get(), 0);
        assert_eq!(unknown.claims.get(), 0);
    }
}

#[test]
fn a_radio_whose_serial_cannot_be_read_is_named_with_the_cause() {
    let target = MockCandidate::with_serial(SERIAL);
    // The descriptor is intact. Only the transfer that reads it fails.
    let unplugged = MockCandidate::failing_read(OTHER);
    let cases = [
        (at(13, Some(OTHER)), RadioRole::Other),
        (at(13, Some(SERIAL)), RadioRole::Requested),
        (at(13, None), RadioRole::Unknown),
    ];
    for (radio, expected) in cases {
        let radios = [(at(12, None), Ok(&target)), (radio.clone(), Ok(&unplugged))];
        let error = open_candidate(radios, Some(SERIAL)).expect_err("unread serial");
        assert!(
            matches!(
                &error,
                SelectionError::SerialRead {
                    radio: named,
                    role,
                    error: cause @ Error::Transfer(TransferError::Disconnected),
                } if *named == radio && *role == expected && cause.kind() == ErrorKind::Disconnected
            ),
            "{error}"
        );
        assert_eq!(target.claims.get(), 0);
        assert_eq!(unplugged.claims.get(), 0);
    }
}

#[test]
fn a_claim_failure_names_the_selected_radio_and_keeps_the_cause() {
    let busy = MockCandidate {
        busy: true,
        ..MockCandidate::with_serial(SERIAL)
    };
    for requested in [None, Some(SERIAL)] {
        let error = open_candidate(scan([Ok(&busy)]), requested).expect_err("claim");
        assert!(matches!(
            error,
            SelectionError::Claim {
                serial: SERIAL,
                error: Error::Busy,
            }
        ));
    }
}

#[test]
fn an_identity_read_failure_names_the_selected_radio_and_keeps_the_cause() {
    let silent = MockCandidate {
        board_reply: None,
        ..MockCandidate::with_serial(SERIAL)
    };
    let error = open_candidate(scan([Ok(&silent)]), Some(SERIAL)).expect_err("identity");
    assert!(matches!(
        error,
        SelectionError::Identity {
            serial: SERIAL,
            error: Error::Transfer(_),
        }
    ));
    assert_eq!(silent.claims.get(), 1);
}

#[test]
fn a_failed_scan_or_open_names_the_scan_or_the_radio_in_the_way() {
    let cases = [
        (
            SelectionError::Scan(Error::Busy),
            "cannot scan for Airspy devices: AIRSPY_ERROR_BUSY (-6): device busy",
        ),
        (
            SelectionError::Open {
                radio: at(12, Some(SERIAL)),
                role: RadioRole::Requested,
                error: Error::Busy,
            },
            "cannot open the requested Airspy at USB bus 003 address 12 \
             (serial 0x1234567890ABCDEF): AIRSPY_ERROR_BUSY (-6): device busy",
        ),
        (
            SelectionError::Open {
                radio: at(13, Some(OTHER)),
                role: RadioRole::Other,
                error: Error::Busy,
            },
            "cannot open another Airspy at USB bus 003 address 13 \
             (serial 0x0000000000000007): AIRSPY_ERROR_BUSY (-6): device busy",
        ),
        (
            SelectionError::Open {
                radio: at(14, None),
                role: RadioRole::Unknown,
                error: Error::Busy,
            },
            "cannot open an Airspy at USB bus 003 address 14: \
             AIRSPY_ERROR_BUSY (-6): device busy",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn a_failure_to_identify_a_radio_says_whether_its_serial_was_read() {
    let cases = [
        (
            SelectionError::SerialRead {
                radio: at(13, Some(OTHER)),
                role: RadioRole::Other,
                error: Error::Busy,
            },
            "cannot read the USB serial of another Airspy at USB bus 003 address 13 \
             (serial 0x0000000000000007): AIRSPY_ERROR_BUSY (-6): device busy",
        ),
        (
            SelectionError::UnusableSerial {
                radio: at(14, None),
                role: RadioRole::Unknown,
            },
            "cannot identify an Airspy at USB bus 003 address 14, \
             its USB serial is missing or malformed",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn a_failure_of_the_selected_radio_names_it_by_serial() {
    let cases = [
        (
            SelectionError::Claim {
                serial: SERIAL,
                error: Error::Busy,
            },
            "cannot claim the Airspy with serial 0x1234567890ABCDEF: \
             AIRSPY_ERROR_BUSY (-6): device busy",
        ),
        (
            SelectionError::Identity {
                serial: SERIAL,
                error: Error::Busy,
            },
            "cannot read the board identity of the Airspy with serial 0x1234567890ABCDEF: \
             AIRSPY_ERROR_BUSY (-6): device busy",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn a_stage_error_prints_its_cause_once() {
    use std::error::Error as _;

    // The cause is part of the message, so it is not also the source. A
    // reporter that walks the chain would print it a second time.
    let errors = [
        SelectionError::Scan(Error::Busy),
        SelectionError::Open {
            radio: at(12, None),
            role: RadioRole::Unknown,
            error: Error::Busy,
        },
        SelectionError::SerialRead {
            radio: at(12, None),
            role: RadioRole::Unknown,
            error: Error::Busy,
        },
        SelectionError::Claim {
            serial: SERIAL,
            error: Error::Busy,
        },
        SelectionError::Identity {
            serial: SERIAL,
            error: Error::Busy,
        },
    ];
    for error in errors {
        assert!(error.source().is_none(), "{error}");
    }
}

#[test]
fn messages_of_the_earlier_variants_are_unchanged() {
    let cases = [
        (
            SelectionError::ZeroSerial,
            "serial zero cannot identify a radio",
        ),
        (SelectionError::NoMatch, "no matching Airspy found"),
        (
            SelectionError::Unidentified,
            "cannot identify every connected Airspy, disconnect other radios and check USB access",
        ),
        (
            SelectionError::Ambiguous,
            "multiple matching Airspy devices, specify a unique serial or connect only the intended radio",
        ),
        (
            SelectionError::Mismatch {
                descriptor: 0x2A,
                board: 7,
            },
            "USB serial 0x000000000000002A differs from board serial 0x0000000000000007",
        ),
        (
            SelectionError::Device(Error::Busy),
            "AIRSPY_ERROR_BUSY (-6): device busy",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}
