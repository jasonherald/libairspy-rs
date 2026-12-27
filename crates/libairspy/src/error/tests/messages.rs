//! `Display` is the C prefix followed by the message.

use super::samples::{assert_covers_every_variant, samples};
use crate::error::Error;

#[test]
fn display_is_the_c_constant_the_code_and_the_message() {
    let samples = samples();
    assert_covers_every_variant(samples.iter().map(|sample| &sample.error));
    for sample in &samples {
        assert_eq!(
            sample.error.to_string(),
            format!("{} ({}): {}", sample.constant, sample.code, sample.message),
        );
        assert_eq!(sample.error.code(), sample.code);
    }
}

#[test]
fn message_is_the_display_text_without_the_c_prefix() {
    for sample in &samples() {
        let message = sample.error.message().to_string();
        assert_eq!(message, sample.message);
        assert!(!message.contains("AIRSPY_ERROR_"), "{message}");
        assert!(
            !message.contains(&format!("({})", sample.code)),
            "{message}"
        );
    }
}

#[test]
fn only_unsupported_prints_a_constant_that_name_does_not_return() {
    // airspy_error_name() in airspy.c has no case for
    // AIRSPY_ERROR_UNSUPPORTED and returns its default string.
    for sample in &samples() {
        let unsupported = matches!(sample.error, Error::Unsupported);
        assert_eq!(
            sample.error.name() == sample.constant,
            !unsupported,
            "{}",
            sample.constant
        );
    }
}

#[test]
fn a_wrapped_usb_error_remains_the_source() {
    use std::error::Error as _;

    let stalled = Error::Transfer(nusb::transfer::TransferError::Stall);
    let source = stalled.source().expect("inner transfer error");
    assert_eq!(source.to_string(), "endpoint stalled");
    assert!(Error::NotFound.source().is_none());
}
