//! What a scan knows about a radio before the radio is opened.

use core::fmt;

use super::serial;

/// Where USB enumeration found a radio, and the serial that the operating
/// system read there without opening the device.
///
/// [`SelectionError`](super::SelectionError) names a radio by it when the
/// radio could not be opened or identified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbLocation {
    bus_id: String,
    device_address: u8,
    serial: Option<u64>,
}

impl UsbLocation {
    /// Describe a radio by hand, for example to test how an application
    /// reports a [`SelectionError`](super::SelectionError). The driver
    /// takes its own values from the scan.
    #[must_use]
    pub fn new(bus_id: impl Into<String>, device_address: u8, serial: Option<u64>) -> Self {
        Self {
            bus_id: bus_id.into(),
            device_address,
            serial,
        }
    }

    /// Keep an enumeration serial only if it is a well-formed, nonzero
    /// Airspy serial.
    pub(super) fn from_enumeration(bus_id: &str, device_address: u8, serial: Option<&str>) -> Self {
        Self::new(bus_id, device_address, serial.and_then(serial::parse_text))
    }

    /// The bus or host controller, as the operating system names it. On
    /// Linux this is the bus number.
    #[must_use]
    pub fn bus_id(&self) -> &str {
        &self.bus_id
    }

    /// The number of the radio on its bus. The operating system assigns a
    /// new one when the radio is plugged in again.
    #[must_use]
    pub const fn device_address(&self) -> u8 {
        self.device_address
    }

    /// The serial that the operating system read when it enumerated the
    /// radio, if it read a well-formed, nonzero Airspy serial.
    ///
    /// It tells you which radio an error is about.
    /// [`Device::open_verified`](crate::Device::open_verified) does not
    /// select by it: it reads the serial descriptor from the opened radio
    /// and checks the board identity.
    #[must_use]
    pub const fn serial(&self) -> Option<u64> {
        self.serial
    }
}

/// Prints `USB bus 003 address 12`, followed by `(serial 0x…)` if the
/// serial is known.
impl fmt::Display for UsbLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            bus_id,
            device_address,
            serial,
        } = self;
        write!(f, "USB bus {bus_id} address {device_address}")?;
        match serial {
            Some(serial) => write!(f, " (serial 0x{serial:016X})"),
            None => Ok(()),
        }
    }
}

/// How a radio that stopped [`Device::open_verified`](crate::Device::open_verified)
/// relates to the serial that was requested.
///
/// A verified open fails if any connected Airspy cannot be opened or
/// identified, because that radio could be a second match. This says
/// whether the radio in the way is the one you asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RadioRole {
    /// Enumeration read the requested serial for this radio.
    Requested,
    /// Enumeration read a different serial, so the requested radio is not
    /// the one that failed. The scan stopped at this radio, so nothing is
    /// known yet about the requested one.
    Other,
    /// No serial was requested, or enumeration read none for this radio.
    Unknown,
}

impl RadioRole {
    pub(super) fn of(radio: &UsbLocation, requested: Option<u64>) -> Self {
        match (requested, radio.serial) {
            (Some(wanted), Some(found)) if wanted == found => Self::Requested,
            (Some(_), Some(_)) => Self::Other,
            _ => Self::Unknown,
        }
    }
}

/// Prints `the requested Airspy`, `another Airspy` or `an Airspy`.
impl fmt::Display for RadioRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Requested => "the requested Airspy",
            Self::Other => "another Airspy",
            Self::Unknown => "an Airspy",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIAL: u64 = 0x1234_5678_90ab_cdef;

    #[test]
    fn an_enumeration_serial_counts_only_if_it_is_a_complete_airspy_serial() {
        let known = UsbLocation::from_enumeration("003", 12, Some("AIRSPY SN:1234567890ABCDEF"));
        assert_eq!(known, UsbLocation::new("003", 12, Some(SERIAL)));
        assert_eq!(known.bus_id(), "003");
        assert_eq!(known.device_address(), 12);
        assert_eq!(known.serial(), Some(SERIAL));
        for text in [
            None,
            Some(""),
            Some("1234567890ABCDEF"),
            Some("AIRSPY SN:0000000000000000"),
            Some("AIRSPY SN:1234567890ABCDEF\n"),
        ] {
            let unknown = UsbLocation::from_enumeration("003", 12, text);
            assert_eq!(unknown, UsbLocation::new("003", 12, None), "{text:?}");
        }
    }

    #[test]
    fn a_location_prints_bus_address_and_a_known_serial() {
        assert_eq!(
            UsbLocation::new("003", 12, Some(SERIAL)).to_string(),
            "USB bus 003 address 12 (serial 0x1234567890ABCDEF)"
        );
        assert_eq!(
            UsbLocation::new("usb1", 255, None).to_string(),
            "USB bus usb1 address 255"
        );
    }

    #[test]
    fn the_role_compares_the_enumeration_serial_with_the_request() {
        let cases = [
            (Some(SERIAL), Some(SERIAL), RadioRole::Requested),
            (Some(SERIAL), Some(7), RadioRole::Other),
            (Some(SERIAL), None, RadioRole::Unknown),
            (None, Some(SERIAL), RadioRole::Unknown),
            (None, None, RadioRole::Unknown),
        ];
        for (requested, enumerated, role) in cases {
            let radio = UsbLocation::new("003", 12, enumerated);
            assert_eq!(RadioRole::of(&radio, requested), role);
        }
    }
}
