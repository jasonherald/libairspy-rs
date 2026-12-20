//! Fail closed when the operation requires one identifiable radio.

use super::{Candidate, Device, Error, airspy_devices};
use crate::device::SERIAL_EXPECTED_LEN;

/// Why [`Device::open_verified`] could not establish one board's identity.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SelectionError {
    /// The requested serial is the C library's wildcard.
    #[error("serial zero cannot identify a radio")]
    ZeroSerial,
    /// No connected radio matched the requested serial, or the scan was empty.
    #[error("no matching Airspy found")]
    NoMatch,
    /// A descriptor is absent, malformed or zero. It could hide another match.
    #[error("cannot identify every connected Airspy, disconnect other radios and check USB access")]
    Unidentified,
    /// More than one radio matched, including duplicate serials.
    #[error(
        "multiple matching Airspy devices, specify a unique serial or connect only the intended radio"
    )]
    Ambiguous,
    /// The opened board reported a different serial from its USB descriptor.
    #[error("USB serial 0x{descriptor:016X} differs from board serial 0x{board:016X}")]
    Mismatch {
        /// Identity read from the USB string descriptor.
        descriptor: u64,
        /// Identity returned by the board after claiming the interface.
        board: u64,
    },
    /// A device could not be enumerated, opened, claimed or queried.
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
    /// Claim and board identity read errors return [`SelectionError::Device`].
    /// A failed rate probe does not bypass identity verification or block
    /// maintenance. [`Device::try_samplerates`] reports rate errors directly.
    ///
    /// Ordinary [`Device::open`] and [`Device::open_serial`] retain their
    /// first-available behavior.
    pub fn open_verified(requested: Option<u64>) -> Result<(Self, u64), SelectionError> {
        if requested == Some(0) {
            return Err(SelectionError::ZeroSerial);
        }
        open_candidate(airspy_devices()?, requested)
    }
}

// STR_PREFIX_SERIAL_AIRSPY_SIZE and SERIAL_AIRSPY_EXPECTED_SIZE in
// airspy.c. Require the complete descriptor here, without strtoull's
// truncation, sign handling or acceptance of a partial hex number.
fn descriptor_serial(descriptor: &str) -> Option<u64> {
    let digits = descriptor.strip_prefix("AIRSPY SN:")?;
    if descriptor.len() != SERIAL_EXPECTED_LEN || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok().filter(|&n| n != 0)
}

fn select<C: Candidate>(
    candidates: impl IntoIterator<Item = crate::Result<C>>,
    requested: Option<u64>,
) -> Result<(C, u64), SelectionError> {
    let mut selected = None;
    for candidate in candidates {
        let candidate = candidate?;
        let serial = candidate
            .serial_descriptor()
            .as_deref()
            .and_then(descriptor_serial)
            .ok_or(SelectionError::Unidentified)?;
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
    candidates: impl IntoIterator<Item = crate::Result<C>>,
    requested: Option<u64>,
) -> Result<(Device, u64), SelectionError> {
    // Retain this exact opened handle through the scan. Reopening by
    // serial after listing could claim a different device on hotplug.
    let (candidate, descriptor) = select(candidates, requested)?;
    let device = Device::from_transport(candidate.claim()?);
    // Airspy firmware airspy_m0.c builds the USB serial from IAP words 2 and 3.
    let [_, _, high, low] = device.partid_serialno()?.serial_no;
    let board = (u64::from(high) << u32::BITS) | u64::from(low);
    if board != descriptor {
        return Err(SelectionError::Mismatch { descriptor, board });
    }
    Ok((device, board))
}
