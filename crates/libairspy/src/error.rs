//! Error type mirroring `enum airspy_error` from `airspy.h`.
//!
//! The C enum's two success values (`AIRSPY_SUCCESS`, `AIRSPY_TRUE`)
//! have no counterpart here — success is `Ok` in Rust. Every error
//! variant keeps its C integer code ([`Error::code`]) and its
//! `airspy_error_name()` string ([`Error::name`]) so tool output stays
//! diffable against the C tools.
//!
//! `Display` prints both in front of the description, as in
//! `AIRSPY_ERROR_NOT_FOUND (-5): device not found`. An application that
//! shows errors to its user can take the description alone from
//! [`Error::message`] and choose its own wording by [`Error::kind`].

use core::fmt;

use nusb::transfer::TransferError;

/// Convenience alias used across the crate.
pub type Result<T> = core::result::Result<T, Error>;

/// Errors reported by the driver, mirroring `enum airspy_error`.
///
/// `Display` prints the C constant, the C code and [`Error::message`].
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// `AIRSPY_ERROR_INVALID_PARAM` (-2)
    InvalidParam,
    /// The requested USB serial identifies multiple radios. The selector
    /// is invalid until only one matching radio is connected.
    AmbiguousSerial {
        /// The nonzero serial shared by the matching descriptors.
        serial: u64,
    },
    /// `AIRSPY_ERROR_NOT_FOUND` (-5)
    NotFound,
    /// `AIRSPY_ERROR_BUSY` (-6)
    Busy,
    /// `AIRSPY_ERROR_NO_MEM` (-11)
    NoMem,
    /// `AIRSPY_ERROR_UNSUPPORTED` (-12)
    Unsupported,
    /// `AIRSPY_ERROR_LIBUSB` (-1000), carrying an underlying `nusb`
    /// device or enumeration error, including a failed bulk endpoint open.
    Usb(#[from] nusb::Error),
    /// `AIRSPY_ERROR_LIBUSB` (-1000), carrying an underlying `nusb`
    /// control transfer error or a bulk transfer error observed during
    /// [`crate::Device::start_rx`] setup. Once startup succeeds the reader
    /// handles subsequent bulk failures through its retry and stop policy.
    Transfer(#[from] TransferError),
    /// A control transfer moved a different byte count than the
    /// request required — usually short, but C's `result != 0` check
    /// on empty requests also lands here with `actual > expected`.
    /// C folds all of these into `AIRSPY_ERROR_LIBUSB`; the port keeps
    /// that code/name for reporting parity while preserving the byte
    /// counts (more-correct deviation).
    TransferLengthMismatch {
        /// Bytes the request required.
        expected: usize,
        /// Bytes actually transferred.
        actual: usize,
    },
    /// The firmware's sample-rate count cannot describe an indexed table.
    InvalidSamplerateCount {
        /// Unmodified count from the device.
        count: u32,
    },
    /// An IQ entry is zero or its real/RAW rate would overflow.
    InvalidSamplerate {
        /// Zero-based firmware table index.
        index: usize,
        /// IQ rate returned by the firmware.
        hz: u32,
    },
    /// `AIRSPY_ERROR_THREAD` (-1001)
    Thread,
    /// `AIRSPY_ERROR_STREAMING_THREAD_ERR` (-1002)
    StreamingThread,
    /// `AIRSPY_ERROR_STREAMING_STOPPED` (-1003)
    StreamingStopped,
    /// `AIRSPY_ERROR_OTHER` (-9999)
    Other,
}

impl Error {
    /// The C `enum airspy_error` integer code for this error.
    #[must_use]
    pub const fn code(&self) -> i32 {
        match self {
            Self::InvalidParam | Self::AmbiguousSerial { .. } => -2,
            Self::NotFound => -5,
            Self::Busy => -6,
            Self::NoMem => -11,
            Self::Unsupported => -12,
            Self::Usb(_)
            | Self::Transfer(_)
            | Self::TransferLengthMismatch { .. }
            | Self::InvalidSamplerateCount { .. }
            | Self::InvalidSamplerate { .. } => -1000,
            Self::Thread => -1001,
            Self::StreamingThread => -1002,
            Self::StreamingStopped => -1003,
            Self::Other => -9999,
        }
    }

    /// The constant name, exactly as `airspy_error_name()` returns it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::InvalidParam | Self::AmbiguousSerial { .. } => "AIRSPY_ERROR_INVALID_PARAM",
            Self::NotFound => "AIRSPY_ERROR_NOT_FOUND",
            Self::Busy => "AIRSPY_ERROR_BUSY",
            Self::NoMem => "AIRSPY_ERROR_NO_MEM",
            // AIRSPY_ERROR_UNSUPPORTED is missing from the C switch in
            // airspy_error_name(), so C returns its default string; we
            // replicate that for output parity with the C tools.
            Self::Unsupported => "airspy unknown error",
            Self::Usb(_)
            | Self::Transfer(_)
            | Self::TransferLengthMismatch { .. }
            | Self::InvalidSamplerateCount { .. }
            | Self::InvalidSamplerate { .. } => "AIRSPY_ERROR_LIBUSB",
            Self::Thread => "AIRSPY_ERROR_THREAD",
            Self::StreamingThread => "AIRSPY_ERROR_STREAMING_THREAD_ERR",
            Self::StreamingStopped => "AIRSPY_ERROR_STREAMING_STOPPED",
            Self::Other => "AIRSPY_ERROR_OTHER",
        }
    }

    /// The constant that `Display` prints. It is [`Error::name`], except
    /// that `airspy_error_name()` has no string for
    /// `AIRSPY_ERROR_UNSUPPORTED`.
    const fn constant(&self) -> &'static str {
        match self {
            Self::Unsupported => "AIRSPY_ERROR_UNSUPPORTED",
            other => other.name(),
        }
    }

    /// The description of this error without the C constant and its code.
    ///
    /// `Display` starts every error with both, for parity with the C
    /// tools. This is the rest, for an application that shows the error
    /// to its user:
    ///
    /// ```
    /// use libairspy_rs::Error;
    ///
    /// let error = Error::NotFound;
    /// assert_eq!(error.message().to_string(), "device not found");
    /// assert_eq!(
    ///     error.to_string(),
    ///     "AIRSPY_ERROR_NOT_FOUND (-5): device not found"
    /// );
    /// ```
    ///
    /// For [`Error::Usb`] and [`Error::Transfer`] the description is the
    /// text of the `nusb` error. That text can contain an error number of
    /// the operating system, such as `interface is busy (errno 16)`.
    #[must_use]
    pub const fn message(&self) -> ErrorMessage<'_> {
        ErrorMessage(self)
    }

    /// The category of this error, for an application that reacts to a
    /// cause instead of to one variant.
    ///
    /// A radio that another program holds, a missing permission and an
    /// unplugged radio all arrive as [`Error::Usb`]. Their kinds differ,
    /// and no `nusb` type is needed to tell them apart:
    ///
    /// ```
    /// use libairspy_rs::{Error, ErrorKind};
    ///
    /// fn advice(error: &Error) -> String {
    ///     match error.kind() {
    ///         ErrorKind::InUse => "Close the other program that uses the radio.".into(),
    ///         ErrorKind::PermissionDenied => "Allow this user to access the radio.".into(),
    ///         ErrorKind::Disconnected => "Plug the radio in again.".into(),
    ///         // More kinds can be added, so keep a fallback.
    ///         _ => error.message().to_string(),
    ///     }
    /// }
    ///
    /// assert_eq!(advice(&Error::NotFound), "device not found");
    /// ```
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidParam | Self::AmbiguousSerial { .. } => ErrorKind::InvalidArgument,
            Self::NotFound => ErrorKind::NotFound,
            Self::Busy => ErrorKind::Busy,
            Self::Unsupported => ErrorKind::Unsupported,
            Self::Usb(error) => ErrorKind::from_usb(error.kind()),
            Self::Transfer(error) => ErrorKind::from_transfer(*error),
            Self::TransferLengthMismatch { .. }
            | Self::InvalidSamplerateCount { .. }
            | Self::InvalidSamplerate { .. } => ErrorKind::Protocol,
            Self::Thread | Self::StreamingThread => ErrorKind::Internal,
            // The driver returns neither NoMem nor StreamingStopped. They
            // exist for their C codes.
            Self::NoMem | Self::StreamingStopped | Self::Other => ErrorKind::Other,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (constant, code) = (self.constant(), self.code());
        write!(f, "{constant} ({code}): {}", self.message())
    }
}

/// The description of an [`Error`] without the C constant and its code.
///
/// [`Error::message`] returns it. Print it with `{}` or turn it into a
/// `String` with `to_string()`.
#[derive(Debug, Clone, Copy)]
pub struct ErrorMessage<'a>(&'a Error);

impl fmt::Display for ErrorMessage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Error::InvalidParam => f.write_str("invalid parameter"),
            Error::AmbiguousSerial { serial } => {
                write!(f, "multiple Airspy devices have serial 0x{serial:016X}")
            }
            Error::NotFound => f.write_str("device not found"),
            Error::Busy => f.write_str("device busy"),
            Error::NoMem => f.write_str("out of memory"),
            Error::Unsupported => f.write_str("operation unsupported"),
            Error::Usb(error) => write!(f, "{error}"),
            Error::Transfer(error) => write!(f, "{error}"),
            Error::TransferLengthMismatch { expected, actual } => write!(
                f,
                "transfer length mismatch, {actual} bytes (expected {expected})"
            ),
            Error::InvalidSamplerateCount { count } => {
                write!(f, "invalid firmware sample-rate count {count}")
            }
            Error::InvalidSamplerate { index, hz } => {
                write!(f, "invalid firmware IQ rate {hz} Hz at index {index}")
            }
            Error::Thread => f.write_str("worker thread failure"),
            Error::StreamingThread => f.write_str("streaming thread failure"),
            Error::StreamingStopped => f.write_str("streaming stopped"),
            Error::Other => f.write_str("unspecified error"),
        }
    }
}

/// The category of an [`Error`], returned by [`Error::kind`].
///
/// More kinds can be added, so a `match` needs a fallback arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The call cannot succeed as it is: a value is out of range, several
    /// radios share the requested serial, or the operating system refused
    /// a USB request as invalid.
    InvalidArgument,
    /// No radio matched, or a radio lacks the USB configuration or
    /// interface that the driver needs.
    NotFound,
    /// The operating system denied access to the radio. On Linux this
    /// usually means that no udev rule grants access to the device.
    PermissionDenied,
    /// Another program, a kernel driver or another handle holds the
    /// radio. [`ErrorKind::Busy`] is the conflict inside one handle.
    InUse,
    /// The radio was unplugged or left the bus.
    Disconnected,
    /// This handle is doing something that excludes the call, such as
    /// receiving or a flash operation. No other program is involved, and
    /// the call can succeed once that work has ended.
    Busy,
    /// The operation is not available on this platform, or not with the
    /// operating system driver that is bound to the radio. On Windows the
    /// radio needs the `WinUSB` driver.
    Unsupported,
    /// The radio answered a request with a USB stall. For a control
    /// request this means that the firmware does not know the command or
    /// does not accept its value.
    Rejected,
    /// A USB request did not complete within its timeout.
    TimedOut,
    /// The answer was unusable: a reply of the wrong length, an invalid
    /// sample-rate table, or a transfer that the bus reported as faulty.
    Protocol,
    /// A failure inside this process that neither the call nor the radio
    /// caused: a worker thread could not start or panicked, or an earlier
    /// panic poisoned a lock.
    Internal,
    /// None of the other kinds.
    Other,
}

impl ErrorKind {
    const fn from_usb(kind: nusb::ErrorKind) -> Self {
        match kind {
            nusb::ErrorKind::Disconnected => Self::Disconnected,
            // nusb's "busy" is a device, interface or endpoint that
            // something else holds.
            nusb::ErrorKind::Busy => Self::InUse,
            nusb::ErrorKind::PermissionDenied => Self::PermissionDenied,
            nusb::ErrorKind::NotFound => Self::NotFound,
            nusb::ErrorKind::Unsupported => Self::Unsupported,
            // nusb's own "other", and kinds that a later nusb adds.
            _ => Self::Other,
        }
    }

    const fn from_transfer(error: TransferError) -> Self {
        match error {
            // nusb cancels a transfer when its timeout elapses, and the
            // driver cancels no control transfer for another reason.
            TransferError::Cancelled => Self::TimedOut,
            TransferError::Stall => Self::Rejected,
            TransferError::Disconnected => Self::Disconnected,
            TransferError::Fault => Self::Protocol,
            TransferError::InvalidArgument => Self::InvalidArgument,
            TransferError::Unknown(_) => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    mod kinds;
    mod messages;
    mod samples;

    use super::*;

    #[test]
    fn error_codes_match_c_enum_airspy_error() {
        // Wire/ABI compatibility with `enum airspy_error` in airspy.h.
        assert_eq!(Error::InvalidParam.code(), -2);
        assert_eq!(Error::NotFound.code(), -5);
        assert_eq!(Error::Busy.code(), -6);
        assert_eq!(Error::NoMem.code(), -11);
        assert_eq!(Error::Unsupported.code(), -12);
        assert_eq!(
            Error::Transfer(nusb::transfer::TransferError::Fault).code(),
            -1000
        );
        assert_eq!(Error::Thread.code(), -1001);
        assert_eq!(Error::StreamingThread.code(), -1002);
        assert_eq!(Error::StreamingStopped.code(), -1003);
        assert_eq!(Error::Other.code(), -9999);
    }

    #[test]
    fn error_names_match_c_airspy_error_name() {
        // Same strings airspy_error_name() returns in airspy.c, so tool
        // output stays diffable against the C tools.
        assert_eq!(Error::InvalidParam.name(), "AIRSPY_ERROR_INVALID_PARAM");
        assert_eq!(Error::NotFound.name(), "AIRSPY_ERROR_NOT_FOUND");
        assert_eq!(Error::Busy.name(), "AIRSPY_ERROR_BUSY");
        assert_eq!(Error::NoMem.name(), "AIRSPY_ERROR_NO_MEM");
        // AIRSPY_ERROR_UNSUPPORTED has no case in C's airspy_error_name()
        // switch — it falls through to the default branch. C-exact means
        // replicating that quirk.
        assert_eq!(Error::Unsupported.name(), "airspy unknown error");
        assert_eq!(
            Error::Transfer(nusb::transfer::TransferError::Fault).name(),
            "AIRSPY_ERROR_LIBUSB"
        );
        assert_eq!(Error::Thread.name(), "AIRSPY_ERROR_THREAD");
        assert_eq!(
            Error::StreamingThread.name(),
            "AIRSPY_ERROR_STREAMING_THREAD_ERR"
        );
        assert_eq!(
            Error::StreamingStopped.name(),
            "AIRSPY_ERROR_STREAMING_STOPPED"
        );
        assert_eq!(Error::Other.name(), "AIRSPY_ERROR_OTHER");
    }

    #[test]
    fn ambiguous_serial_reports_the_invalid_selector() {
        let error = Error::AmbiguousSerial { serial: 42 };
        assert_eq!(error.code(), -2);
        assert_eq!(error.name(), "AIRSPY_ERROR_INVALID_PARAM");
        assert!(error.to_string().contains("0x000000000000002A"));
    }

    #[test]
    fn transfer_length_mismatch_reports_like_c_libusb_error() {
        // Rust-side precision, C-compatible reporting: a length
        // mismatch is AIRSPY_ERROR_LIBUSB (-1000) to anything reading
        // codes/names, while the variant carries the byte counts.
        let err = Error::TransferLengthMismatch {
            expected: 4,
            actual: 1,
        };
        assert_eq!(err.code(), -1000);
        assert_eq!(err.name(), "AIRSPY_ERROR_LIBUSB");
        let msg = err.to_string();
        assert!(msg.contains('4') && msg.contains('1'), "got: {msg}");
    }

    #[test]
    fn transfer_errors_convert_into_transfer_variant() {
        use nusb::transfer::TransferError;
        let err: Error = TransferError::Stall.into();
        assert!(matches!(err, Error::Transfer(TransferError::Stall)));
    }

    #[test]
    fn display_includes_name_and_code() {
        // C tools print e.g. "AIRSPY_ERROR_NOT_FOUND (-5)"; Display keeps
        // both pieces available in one string.
        let msg = Error::NotFound.to_string();
        assert!(msg.contains("AIRSPY_ERROR_NOT_FOUND"), "got: {msg}");
        assert!(msg.contains("-5"), "got: {msg}");
    }
}
