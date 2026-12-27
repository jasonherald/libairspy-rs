//! Fail closed when the operation requires one identifiable radio.

use super::{Candidate, Device, Error, RadioRole, Scanned, UsbLocation, located_airspy_devices};

/// Why [`Device::open_verified`] could not establish one board's identity.
///
/// The variant says which stage failed, and through it which radio the
/// failure is about: [`Scan`](Self::Scan) concerns the whole scan,
/// [`Open`](Self::Open), [`SerialRead`](Self::SerialRead) and
/// [`UnusableSerial`](Self::UnusableSerial) name a radio and its
/// [`RadioRole`], and [`Claim`](Self::Claim), [`Identity`](Self::Identity)
/// and [`Mismatch`](Self::Mismatch) concern the radio that was selected.
///
/// A variant that carries an [`Error`] prints it as part of its own
/// message and does not return it from `source()`, so a report that walks
/// the error chain prints the cause once. Match the variant to reach it.
///
/// ```
/// use libairspy_rs::{Error, ErrorKind, RadioRole, SelectionError, UsbLocation};
///
/// fn explain(error: &SelectionError) -> String {
///     match error {
///         SelectionError::Claim { error, .. } if error.kind() == ErrorKind::InUse => {
///             "Another program is using the selected radio.".into()
///         }
///         SelectionError::Open { role: RadioRole::Requested, error, .. }
///             if error.kind() == ErrorKind::PermissionDenied =>
///         {
///             "Allow this user to access the selected radio.".into()
///         }
///         SelectionError::Open { radio, role: RadioRole::Other, .. } => {
///             format!("A different Airspy at {radio} cannot be opened. Unplug it or fix access to it.")
///         }
///         // More variants can be added, so keep a fallback.
///         other => other.to_string(),
///     }
/// }
///
/// let in_the_way = SelectionError::Open {
///     radio: UsbLocation::new("001", 9, Some(7)),
///     role: RadioRole::Other,
///     error: Error::NotFound,
/// };
/// assert_eq!(
///     explain(&in_the_way),
///     "A different Airspy at USB bus 001 address 9 (serial 0x0000000000000007) \
///      cannot be opened. Unplug it or fix access to it."
/// );
/// assert_eq!(explain(&SelectionError::NoMatch), "no matching Airspy found");
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SelectionError {
    /// The requested serial is the C library's wildcard.
    #[error("serial zero cannot identify a radio")]
    ZeroSerial,
    /// The USB scan itself failed, so no radio was examined.
    #[error("cannot scan for Airspy devices: {0}")]
    Scan(Error),
    /// A connected Airspy could not be opened, so its serial descriptor
    /// could not be read. It could hide another match.
    #[error("cannot open {role} at {radio}: {error}")]
    Open {
        /// Where enumeration found the radio.
        radio: UsbLocation,
        /// Whether it is the requested radio.
        role: RadioRole,
        /// Why it could not be opened.
        error: Error,
    },
    /// A connected Airspy was opened, but the read of its serial
    /// descriptor failed, for example because it timed out or the radio
    /// was unplugged. It could hide another match.
    #[error("cannot read the USB serial of {role} at {radio}: {error}")]
    SerialRead {
        /// Where enumeration found the radio.
        radio: UsbLocation,
        /// Whether it is the requested radio.
        role: RadioRole,
        /// Why the read failed.
        error: Error,
    },
    /// A connected Airspy was opened, but it has no serial descriptor, or
    /// the descriptor is malformed or zero. It could hide another match.
    #[error("cannot identify {role} at {radio}, its USB serial is missing or malformed")]
    UnusableSerial {
        /// Where enumeration found the radio.
        radio: UsbLocation,
        /// Whether it is the requested radio.
        role: RadioRole,
    },
    /// No connected radio matched the requested serial, or the scan was empty.
    #[error("no matching Airspy found")]
    NoMatch,
    /// More than one radio matched, including duplicate serials.
    #[error(
        "multiple matching Airspy devices, specify a unique serial or connect only the intended radio"
    )]
    Ambiguous,
    /// The selected radio could not be claimed, for example because
    /// another program holds it. No other radio is tried.
    #[error("cannot claim the Airspy with serial 0x{serial:016X}: {error}")]
    Claim {
        /// The serial read from the radio's USB descriptor.
        serial: u64,
        /// Why the claim failed.
        error: Error,
    },
    /// The selected radio was claimed, but its board identity could not
    /// be read.
    #[error("cannot read the board identity of the Airspy with serial 0x{serial:016X}: {error}")]
    Identity {
        /// The serial read from the radio's USB descriptor.
        serial: u64,
        /// Why the read failed.
        error: Error,
    },
    /// The opened board reported a different serial from its USB descriptor.
    #[error("USB serial 0x{descriptor:016X} differs from board serial 0x{board:016X}")]
    Mismatch {
        /// Identity read from the USB string descriptor.
        descriptor: u64,
        /// Identity returned by the board after claiming the interface.
        board: u64,
    },
    /// A descriptor is absent, malformed or zero.
    ///
    /// [`Device::open_verified`] no longer returns this. It returns
    /// [`SerialRead`](Self::SerialRead) or
    /// [`UnusableSerial`](Self::UnusableSerial), which name the radio.
    #[error("cannot identify every connected Airspy, disconnect other radios and check USB access")]
    Unidentified,
    /// A device error that has no stage.
    ///
    /// [`Device::open_verified`] no longer returns this. It reports a
    /// failed scan, open, serial read, claim or identity read by its own
    /// variant. This
    /// one remains for an [`Error`] that a caller converts with `From`.
    #[error(transparent)]
    Device(#[from] Error),
}

impl Device {
    /// Open one unambiguous radio and return its verified 64-bit serial.
    ///
    /// With `None`, exactly one Airspy must be present. With `Some(serial)`,
    /// exactly one must match the nonzero serial. All Airspy candidates must
    /// have readable, well-formed, nonzero USB serials in either case.
    ///
    /// This checks the entire scan before claiming the selected handle and
    /// compares its USB identity with [`Device::partid_serialno`]. A busy
    /// target or failed identity check ends the operation without trying a
    /// different radio. Use this for operations such as firmware updates.
    ///
    /// Each failure names its stage. A failed scan returns
    /// [`SelectionError::Scan`]. A radio that cannot be opened, whose
    /// serial cannot be read or that has no usable serial returns
    /// [`SelectionError::Open`], [`SelectionError::SerialRead`] or
    /// [`SelectionError::UnusableSerial`] with its [`UsbLocation`]. A
    /// failed claim or board identity read of the selected radio returns
    /// [`SelectionError::Claim`] or [`SelectionError::Identity`] with its
    /// serial.
    /// A failed rate probe does not bypass identity verification or block
    /// maintenance. [`Device::try_samplerates`] reports rate errors directly.
    ///
    /// [`Device::open_serial`] skips unreadable candidates and checks only
    /// the USB serial. [`Device::open`] selects the first available radio.
    pub fn open_verified(requested: Option<u64>) -> Result<(Self, u64), SelectionError> {
        if requested == Some(0) {
            return Err(SelectionError::ZeroSerial);
        }
        let scan = located_airspy_devices().map_err(SelectionError::Scan)?;
        open_candidate(scan, requested)
    }
}

/// One radio of the scan with its serial, or the error that names it.
fn identify<C: Candidate>(
    (radio, opened): Scanned<C>,
    requested: Option<u64>,
) -> Result<(C, u64), SelectionError> {
    let role = RadioRole::of(&radio, requested);
    let candidate = match opened {
        Ok(candidate) => candidate,
        Err(error) => return Err(SelectionError::Open { radio, role, error }),
    };
    match candidate.read_serial() {
        Ok(Some(serial)) => Ok((candidate, serial)),
        Ok(None) => Err(SelectionError::UnusableSerial { radio, role }),
        Err(error) => Err(SelectionError::SerialRead { radio, role, error }),
    }
}

fn select<C: Candidate>(
    scan: impl IntoIterator<Item = Scanned<C>>,
    requested: Option<u64>,
) -> Result<(C, u64), SelectionError> {
    let mut selected = None;
    for scanned in scan {
        let (candidate, serial) = identify(scanned, requested)?;
        if requested.is_some_and(|wanted| wanted != serial) {
            continue;
        }
        if selected.is_some() {
            return Err(SelectionError::Ambiguous);
        }
        selected = Some((candidate, serial));
    }
    selected.ok_or(SelectionError::NoMatch)
}

pub(super) fn open_candidate<C: Candidate>(
    scan: impl IntoIterator<Item = Scanned<C>>,
    requested: Option<u64>,
) -> Result<(Device, u64), SelectionError> {
    // Retain this exact opened handle through the scan. Reopening by
    // serial after listing could claim a different device on hotplug.
    let (candidate, serial) = select(scan, requested)?;
    let transport = candidate
        .claim()
        .map_err(|error| SelectionError::Claim { serial, error })?;
    let device = Device::from_transport(transport);
    let identity = device
        .partid_serialno()
        .map_err(|error| SelectionError::Identity { serial, error })?;
    // Airspy firmware airspy_m0.c builds the USB serial from IAP words 2 and 3.
    let [_, _, high, low] = identity.serial_no;
    let board = (u64::from(high) << u32::BITS) | u64::from(low);
    if board != serial {
        return Err(SelectionError::Mismatch {
            descriptor: serial,
            board,
        });
    }
    Ok((device, board))
}
