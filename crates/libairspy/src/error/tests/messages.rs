//! `Display` is the C prefix followed by the message.

use super::samples::{assert_covers_every_variant, samples};
use crate::error::Error;
use nusb::transfer::TransferError;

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
fn name_is_the_c_constant_of_every_error() {
    // airspy_error_name() in airspy.c has no case for
    // AIRSPY_ERROR_UNSUPPORTED and returns "airspy unknown error" for it.
    // The driver does not copy that mistake (#243).
    for sample in &samples() {
        assert_eq!(sample.error.name(), sample.constant);
    }
    assert_eq!(Error::Unsupported.name(), "AIRSPY_ERROR_UNSUPPORTED");
}

/// What a report that walks the error chain prints, as anyhow's `{:#}`
/// does: the error, then each source after a colon.
fn with_chain(error: &dyn std::error::Error) -> String {
    let mut report = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        report.push_str(": ");
        report.push_str(&cause.to_string());
        source = cause.source();
    }
    report
}

#[test]
fn a_report_that_walks_the_chain_prints_a_transfer_error_once() {
    let stalled = Error::Transfer(TransferError::Stall);
    assert_eq!(
        with_chain(&stalled),
        "AIRSPY_ERROR_LIBUSB (-1000): endpoint stalled"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_report_that_walks_the_chain_prints_a_usb_error_once() {
    let usb = super::samples::usb_error();
    let text = usb.to_string();
    assert_ne!(text, "");
    let report = with_chain(&Error::Usb(usb));
    assert_eq!(report, format!("AIRSPY_ERROR_LIBUSB (-1000): {text}"));
    assert_eq!(report.matches(&text).count(), 1, "{report}");
}

#[test]
fn the_chain_adds_nothing_to_what_an_error_prints() {
    // The message of every variant holds all that the error has to say,
    // so no variant has a source. One would repeat a part of the message.
    let samples = samples();
    assert_covers_every_variant(samples.iter().map(|sample| &sample.error));
    for sample in &samples {
        assert_eq!(with_chain(&sample.error), sample.error.to_string());
    }
}

#[test]
fn a_usb_error_stays_in_reach_of_a_match() {
    let stalled: Error = TransferError::Stall.into();
    assert!(matches!(stalled, Error::Transfer(TransferError::Stall)));
    #[cfg(target_os = "linux")]
    {
        let usb = super::samples::usb_error();
        let text = usb.to_string();
        let wrapped: Error = usb.into();
        assert!(matches!(&wrapped, Error::Usb(inner) if inner.to_string() == text));
    }
}
