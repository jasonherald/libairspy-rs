//! Each error has a kind that an application can act on.

use super::samples::assert_covers_every_variant;
use crate::error::{Error, ErrorKind};
use nusb::transfer::TransferError;

/// Every variant that carries no USB error.
const DRIVER_ERRORS: [(Error, ErrorKind); 13] = [
    (Error::InvalidParam, ErrorKind::InvalidArgument),
    (
        Error::AmbiguousSerial { serial: 7 },
        ErrorKind::InvalidArgument,
    ),
    (Error::NotFound, ErrorKind::NotFound),
    (Error::Busy, ErrorKind::Busy),
    (Error::Unsupported, ErrorKind::Unsupported),
    (
        Error::TransferLengthMismatch {
            expected: 4,
            actual: 1,
        },
        ErrorKind::Protocol,
    ),
    (
        Error::InvalidSamplerateCount { count: 0 },
        ErrorKind::Protocol,
    ),
    (
        Error::InvalidSamplerate { index: 0, hz: 0 },
        ErrorKind::Protocol,
    ),
    (Error::Thread, ErrorKind::Internal),
    (Error::StreamingThread, ErrorKind::Internal),
    // The driver returns neither of these two. They exist for the C
    // codes, and get a kind of their own once something returns them.
    (Error::NoMem, ErrorKind::Other),
    (Error::StreamingStopped, ErrorKind::Other),
    (Error::Other, ErrorKind::Other),
];

const TRANSFER_ERRORS: [(TransferError, ErrorKind); 6] = [
    // nusb reports a transfer that ran into its timeout as cancelled.
    (TransferError::Cancelled, ErrorKind::TimedOut),
    (TransferError::Stall, ErrorKind::Rejected),
    (TransferError::Disconnected, ErrorKind::Disconnected),
    (TransferError::Fault, ErrorKind::Protocol),
    (TransferError::InvalidArgument, ErrorKind::InvalidArgument),
    (TransferError::Unknown(71), ErrorKind::Other),
];

fn cases() -> Vec<(Error, ErrorKind)> {
    let mut cases = DRIVER_ERRORS.to_vec();
    cases.extend(
        TRANSFER_ERRORS
            .into_iter()
            .map(|(transfer, kind)| (Error::Transfer(transfer), kind)),
    );
    #[cfg(target_os = "linux")]
    {
        let usb = super::samples::usb_error();
        let kind = ErrorKind::from_usb(usb.kind());
        cases.push((Error::Usb(usb), kind));
    }
    cases
}

#[test]
fn every_variant_has_the_expected_kind() {
    let cases = cases();
    assert_covers_every_variant(cases.iter().map(|(error, _)| error));
    for (error, kind) in &cases {
        assert_eq!(error.kind(), *kind, "{error:?}");
    }
}

#[test]
fn usb_errors_take_their_kind_from_nusb() {
    use nusb::ErrorKind as Usb;

    // nusb::Error has private constructors, so the mapping is checked on
    // the kinds themselves.
    let cases = [
        (Usb::Disconnected, ErrorKind::Disconnected),
        (Usb::Busy, ErrorKind::InUse),
        (Usb::PermissionDenied, ErrorKind::PermissionDenied),
        (Usb::NotFound, ErrorKind::NotFound),
        (Usb::Unsupported, ErrorKind::Unsupported),
        (Usb::Other, ErrorKind::Other),
    ];
    for (usb, kind) in cases {
        assert_eq!(ErrorKind::from_usb(usb), kind, "{usb:?}");
    }
}

#[test]
fn another_programs_claim_differs_from_a_conflict_inside_the_driver() {
    assert_ne!(
        ErrorKind::from_usb(nusb::ErrorKind::Busy),
        Error::Busy.kind()
    );
}
