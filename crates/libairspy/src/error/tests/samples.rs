//! One value of every variant, shared by the message and kind tests.

use crate::error::Error;
use nusb::transfer::TransferError;

/// What `Display` prints for one error: the C constant, the C code and
/// the text after the prefix. The literals are independent of the tables
/// in the driver.
pub(super) struct Sample {
    pub(super) error: Error,
    pub(super) constant: &'static str,
    pub(super) code: i32,
    pub(super) message: String,
}

/// One constant of `enum airspy_error` with its value.
type CError = (&'static str, i32);

// Transcribed from `enum airspy_error` in airspy.h, independently of
// `Error::code` and `Error::name`.
const INVALID_PARAM: CError = ("AIRSPY_ERROR_INVALID_PARAM", -2);
const NOT_FOUND: CError = ("AIRSPY_ERROR_NOT_FOUND", -5);
const BUSY: CError = ("AIRSPY_ERROR_BUSY", -6);
const NO_MEM: CError = ("AIRSPY_ERROR_NO_MEM", -11);
const UNSUPPORTED: CError = ("AIRSPY_ERROR_UNSUPPORTED", -12);
const LIBUSB: CError = ("AIRSPY_ERROR_LIBUSB", -1000);
const THREAD: CError = ("AIRSPY_ERROR_THREAD", -1001);
const STREAMING_THREAD_ERR: CError = ("AIRSPY_ERROR_STREAMING_THREAD_ERR", -1002);
const STREAMING_STOPPED: CError = ("AIRSPY_ERROR_STREAMING_STOPPED", -1003);
const OTHER: CError = ("AIRSPY_ERROR_OTHER", -9999);

/// Every variant that needs no USB error, with the C constant it
/// reports and its message.
const ROWS: [(Error, CError, &str); 14] = [
    (Error::InvalidParam, INVALID_PARAM, "invalid parameter"),
    (
        Error::AmbiguousSerial { serial: 0x2A },
        INVALID_PARAM,
        "multiple Airspy devices have serial 0x000000000000002A",
    ),
    (Error::NotFound, NOT_FOUND, "device not found"),
    (Error::Busy, BUSY, "device busy"),
    (Error::NoMem, NO_MEM, "out of memory"),
    (Error::Unsupported, UNSUPPORTED, "operation unsupported"),
    (
        Error::Transfer(TransferError::Stall),
        LIBUSB,
        "endpoint stalled",
    ),
    (
        Error::TransferLengthMismatch {
            expected: 4,
            actual: 1,
        },
        LIBUSB,
        "transfer length mismatch, 1 bytes (expected 4)",
    ),
    (
        Error::InvalidSamplerateCount { count: 65 },
        LIBUSB,
        "invalid firmware sample-rate count 65",
    ),
    (
        Error::InvalidSamplerate { index: 3, hz: 0 },
        LIBUSB,
        "invalid firmware IQ rate 0 Hz at index 3",
    ),
    (Error::Thread, THREAD, "worker thread failure"),
    (
        Error::StreamingThread,
        STREAMING_THREAD_ERR,
        "streaming thread failure",
    ),
    (
        Error::StreamingStopped,
        STREAMING_STOPPED,
        "streaming stopped",
    ),
    (Error::Other, OTHER, "unspecified error"),
];

/// Every variant once. `Usb` is present where nusb can produce a real
/// error without a USB device.
pub(super) fn samples() -> Vec<Sample> {
    let samples = ROWS
        .into_iter()
        .map(|(error, (constant, code), message)| Sample {
            error,
            constant,
            code,
            message: message.to_owned(),
        });
    #[cfg(target_os = "linux")]
    let samples = samples.chain([usb_sample()]);
    samples.collect()
}

#[cfg(target_os = "linux")]
fn usb_sample() -> Sample {
    let usb = usb_error();
    let (constant, code) = LIBUSB;
    Sample {
        message: usb.to_string(),
        error: Error::Usb(usb),
        constant,
        code,
    }
}

/// A real `nusb::Error`. Its constructors are private, so let nusb fail
/// to read USB descriptors from a file that has none. This opens no USB
/// device.
#[cfg(target_os = "linux")]
pub(super) fn usb_error() -> nusb::Error {
    use nusb::MaybeFuture as _;

    let not_usb = std::fs::File::open("/dev/null").expect("null device");
    nusb::Device::from_fd(not_usb.into())
        .wait()
        .expect_err("nusb rejects a file without USB descriptors")
}

/// The number of variants. A new variant fails to compile in
/// [`position`] until it gets a number, and then fails
/// [`assert_covers_every_variant`] until it gets a sample.
const VARIANTS: usize = 15;

const USB_POSITION: usize = 6;

const fn position(error: &Error) -> usize {
    match error {
        Error::InvalidParam => 0,
        Error::AmbiguousSerial { .. } => 1,
        Error::NotFound => 2,
        Error::Busy => 3,
        Error::NoMem => 4,
        Error::Unsupported => 5,
        Error::Usb(_) => USB_POSITION,
        Error::Transfer(_) => 7,
        Error::TransferLengthMismatch { .. } => 8,
        Error::InvalidSamplerateCount { .. } => 9,
        Error::InvalidSamplerate { .. } => 10,
        Error::Thread => 11,
        Error::StreamingThread => 12,
        Error::StreamingStopped => 13,
        Error::Other => 14,
    }
}

/// `Usb` is exempt where no real `nusb::Error` is available.
pub(super) fn assert_covers_every_variant<'a>(errors: impl IntoIterator<Item = &'a Error>) {
    let mut seen: Vec<usize> = errors.into_iter().map(position).collect();
    seen.sort_unstable();
    seen.dedup();
    let expected: Vec<usize> = (0..VARIANTS)
        .filter(|&variant| cfg!(target_os = "linux") || variant != USB_POSITION)
        .collect();
    assert_eq!(seen, expected);
}
