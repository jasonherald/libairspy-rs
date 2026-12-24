//! Discover radios lazily and claim only the selected interface.
//! The scan operates on opened candidates so it can run against
//! test doubles without accessing the host USB bus.

mod serial;
mod verified;

use std::collections::HashSet;
use std::sync::Arc;

use nusb::MaybeFuture as _;

use super::{AIRSPY_USB_PID, AIRSPY_USB_VID, Device, USB_INTERFACE, serial_filter};
use crate::error::{Error, Result};
use crate::transport::{NusbTransport, UsbTransport};

pub use verified::SelectionError;

/// Timeout for the serial string-descriptor reads. libusb's
/// `libusb_get_string_descriptor_ascii` hardcodes 1000 ms; match it.
const DESCRIPTOR_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(1);

/// USB configuration selected on open (`libusb_set_configuration(dev_handle, 1)`
/// in `airspy_open_device`).
const USB_CONFIGURATION: u8 = 1;

/// An opened candidate, before any interface is claimed. Listing and
/// selecting by serial must never configure an unrelated radio.
trait Candidate {
    fn serial_descriptor(&self) -> Option<Vec<u8>>;
    fn claim(self) -> Result<Arc<dyn UsbTransport>>;

    fn serial(&self) -> Option<u64> {
        serial::parse(&self.serial_descriptor()?)
    }
}

/// Enumeration errors apply to the whole scan. Open each matching device
/// lazily so a failed open only affects that candidate and the scan can
/// stop early for an unfiltered open.
fn airspy_devices() -> Result<impl Iterator<Item = Result<nusb::Device>>> {
    // Keep even accidental calls in library unit tests off the host USB
    // bus. The ignored integration tests link the regular library.
    if cfg!(test) {
        return Err(Error::Unsupported);
    }
    Ok(nusb::list_devices()
        .wait()?
        .filter(|info| info.vendor_id() == AIRSPY_USB_VID && info.product_id() == AIRSPY_USB_PID)
        .map(|info| info.open().wait().map_err(Error::from)))
}

/// Read an Airspy's serial the way the C library does
/// (`airspy_list_devices` / `airspy_open_sn`): open the device and read
/// its serial *string descriptor*, rather than trusting nusb's
/// enumeration-time [`nusb::DeviceInfo::serial_number`], which can be `None`
/// even for a present device — dropping a supported Airspy and making
/// `open_serial` return `NotFound` (issue #75, finding #1).
///
/// Returns `None` when the device has no serial descriptor index, the
/// descriptor read fails or the string is unavailable.
///
/// [`nusb::DeviceInfo::serial_number`]: https://docs.rs/nusb/0.2.7/nusb/struct.DeviceInfo.html#method.serial_number
fn read_serial_descriptor(device: &nusb::Device) -> Option<Vec<u8>> {
    // C only reads when iSerialNumber > 0.
    let index = device.device_descriptor().serial_number_string_index()?;
    // libusb_get_string_descriptor_ascii reads the language-ID table and
    // uses the first entry; fall back to US English (the Airspy firmware's
    // language) if that query fails or is empty.
    let language_id = device
        .get_string_descriptor_supported_languages(DESCRIPTOR_TIMEOUT)
        .wait()
        .ok()
        .and_then(|mut langs| langs.next())
        .unwrap_or(nusb::descriptors::language_id::US_ENGLISH);
    device
        .get_descriptor(
            serial::STRING_DESCRIPTOR,
            index.get(),
            language_id,
            DESCRIPTOR_TIMEOUT,
        )
        .wait()
        .ok()
}

impl Candidate for nusb::Device {
    fn serial_descriptor(&self) -> Option<Vec<u8>> {
        read_serial_descriptor(self)
    }

    /// Kernel-driver detach + `set_configuration(1)` +
    /// `claim_interface(0)`, exactly as `airspy_open_device` does.
    ///
    /// nusb's `detach_and_claim_interface` performs the Linux-only
    /// kernel-driver detach; the configuration is (re)set only when it
    /// isn't already active, mirroring rusb's `set_active_configuration`
    /// and avoiding a needless device reset.
    fn claim(self) -> Result<Arc<dyn UsbTransport>> {
        let active = self
            .active_configuration()
            .map_or(0, |config| config.configuration_value());
        if active != USB_CONFIGURATION {
            self.set_configuration(USB_CONFIGURATION).wait()?;
        }
        let interface = self.detach_and_claim_interface(USB_INTERFACE).wait()?;
        Ok(Arc::new(NusbTransport::new(interface)))
    }
}

/// List unique, nonzero USB serials in discovery order.
///
/// Skip devices that cannot be opened or identified and omit every copy
/// of a duplicate serial. A valid descriptor contains exactly `AIRSPY SN:`
/// and 16 ASCII hex digits, with either case allowed for the digits.
/// This best-effort scan does not claim interfaces or verify board IDs.
pub fn list_devices() -> Result<Vec<u64>> {
    Ok(list_serials(airspy_devices()?))
}

fn list_serials<C: Candidate>(candidates: impl IntoIterator<Item = Result<C>>) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    let mut serials = Vec::new();
    for serial in candidates.into_iter().flatten().filter_map(|c| c.serial()) {
        if seen.insert(serial) {
            serials.push(serial);
        } else {
            duplicates.insert(serial);
        }
    }
    serials.retain(|serial| !duplicates.contains(serial));
    serials
}

impl Device {
    /// Open the first Airspy found (`airspy_open`).
    ///
    /// An unreadable or malformed sample-rate table disables rate selection
    /// and RX on this handle. [`Device::try_samplerates`] reports the cause.
    /// Identity and maintenance operations remain available on the same radio.
    ///
    /// After successful rate discovery, opening restores unpacked ADC
    /// data, including after a previous process used packing. If packing
    /// configuration fails, [`Device::start_rx`] retries it before enabling RX.
    pub fn open() -> Result<Self> {
        Self::open_matching(airspy_devices()?, None)
    }

    /// Open the Airspy with the given USB serial number (`airspy_open_sn`).
    /// This uses the same rate checks and unpacked default as [`Device::open`].
    ///
    /// Zero opens the first available device, as in the C library.
    /// A nonzero request follows the descriptor rules of [`list_devices`].
    /// Multiple readable matches return [`Error::AmbiguousSerial`] before
    /// any claim. A unique match returns its own claim error on failure.
    /// Use [`Device::open_verified`] to reject unidentified candidates and
    /// check the board identity as well.
    pub fn open_serial(serial_number: u64) -> Result<Self> {
        Self::open_matching(airspy_devices()?, serial_filter(serial_number))
    }

    fn open_matching<C: Candidate>(
        candidates: impl IntoIterator<Item = Result<C>>,
        serial_number: Option<u64>,
    ) -> Result<Self> {
        let devices = candidates.into_iter().flatten();
        if let Some(wanted) = serial_number {
            // Keep the original handle. Reopening by serial after scanning
            // would allow a hotplug to redirect the claim.
            let mut matches = devices.filter(|device| device.serial() == Some(wanted));
            let target = matches.next().ok_or(Error::NotFound)?;
            if matches.next().is_some() {
                return Err(Error::AmbiguousSerial { serial: wanted });
            }
            return target.claim().map(Self::from_transport);
        }
        // Like airspy_open_device, keep scanning on open or claim failure.
        for device in devices {
            if let Ok(handle) = device.claim() {
                return Ok(Self::from_transport(handle));
            }
        }
        Err(Error::NotFound)
    }
}

#[cfg(test)]
mod tests {
    mod selection;

    use super::*;
    use crate::transport::mock::{MockTransport, wire};
    use std::cell::Cell;

    #[test]
    fn library_unit_tests_block_physical_discovery() {
        // Check the boundary itself. No candidate is opened even if this
        // guard regresses, because opening requires advancing the iterator.
        assert!(matches!(airspy_devices(), Err(Error::Unsupported)));
    }

    // Physical discovery belongs in tests/device.rs. Record descriptor
    // reads and claim attempts separately from the transport's USB traffic.
    #[derive(Default)]
    struct MockCandidate {
        descriptor: Option<Vec<u8>>,
        board_serial: Option<u64>,
        missing_rates: bool,
        busy: bool,
        reads: Cell<usize>,
        claims: Cell<usize>,
        transport: Arc<MockTransport>,
    }

    impl MockCandidate {
        fn with_serial(serial: u64) -> Self {
            Self {
                descriptor: Some(serial::usb_string(&format!("AIRSPY SN:{serial:016X}"))),
                board_serial: Some(serial),
                ..Self::default()
            }
        }
    }

    impl Candidate for &MockCandidate {
        fn serial_descriptor(&self) -> Option<Vec<u8>> {
            self.reads.set(self.reads.get() + 1);
            self.descriptor.clone()
        }

        fn claim(self) -> Result<Arc<dyn UsbTransport>> {
            self.claims.set(self.claims.get() + 1);
            if self.busy {
                return Err(Error::Busy);
            }
            let mut reads = if self.missing_rates {
                vec![Ok(0_u32.to_le_bytes().to_vec())]
            } else {
                vec![
                    Ok(1_u32.to_le_bytes().to_vec()),
                    Ok(6_000_000_u32.to_le_bytes().to_vec()),
                    Ok(vec![1]),
                ]
            };
            if let Some(serial) = self.board_serial {
                // Two part ID words and two unused serial words precede
                // the high and low serial words on the wire.
                let mut raw = vec![0; 16];
                let bytes = serial.to_le_bytes();
                raw.extend_from_slice(&bytes[4..]);
                raw.extend_from_slice(&bytes[..4]);
                reads.push(Ok(raw));
            }
            self.transport.script_reads(reads);
            Ok(self.transport.clone())
        }
    }

    #[test]
    fn empty_scan_has_no_serials_or_device() {
        let empty: [Result<&MockCandidate>; 0] = [];
        assert_eq!(list_serials(empty), []);
        assert!(matches!(
            Device::open_matching::<&MockCandidate>([], None),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn listing_skips_failed_opens_and_missing_serials_without_claiming() {
        let first = MockCandidate::with_serial(42);
        let unreadable = MockCandidate::default();
        let last = MockCandidate::with_serial(7);
        let scan = [Ok(&first), Err(Error::Busy), Ok(&unreadable), Ok(&last)];
        assert_eq!(list_serials(scan), [42, 7]);
        for candidate in [&first, &unreadable, &last] {
            assert_eq!(candidate.reads.get(), 1);
            assert_eq!(candidate.claims.get(), 0);
        }
    }

    #[test]
    fn unfiltered_open_skips_failures_without_reading_serials() {
        let busy = MockCandidate {
            busy: true,
            ..MockCandidate::default()
        };
        let available = MockCandidate::default();
        let scan = [Err(Error::Other), Ok(&busy), Ok(&available)];
        let device = Device::open_matching(scan, None).expect("first available radio");
        for candidate in [&busy, &available] {
            assert_eq!(candidate.reads.get(), 0);
            assert_eq!(candidate.claims.get(), 1);
        }
        assert_eq!(device.packing_enabled, Some(false));
    }

    #[test]
    fn serial_open_checks_for_duplicates_before_claiming_the_only_match() {
        let unreadable = MockCandidate::default();
        let other = MockCandidate::with_serial(7);
        let wanted = MockCandidate::with_serial(42);
        let last = MockCandidate::with_serial(8);
        let mut scan = [
            Ok(&unreadable),
            Ok(&other),
            Ok(&wanted),
            Err(Error::Other),
            Ok(&last),
        ]
        .into_iter();
        let device = Device::open_matching(&mut scan, Some(42)).expect("matching radio");
        assert_eq!(scan.len(), 0);
        assert_eq!(last.reads.get(), 1);
        assert_eq!(last.claims.get(), 0);
        assert_eq!(unreadable.claims.get(), 0);
        assert_eq!(other.claims.get(), 0);
        assert_eq!(wanted.claims.get(), 1);
        let calls = wanted.transport.take_recorded();
        assert_eq!(device.samplerates(), [6_000_000]);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].request, wire::GET_SAMPLERATES);
        assert_eq!(calls[1].request, wire::GET_SAMPLERATES);
        assert_eq!(calls[2].request, wire::SET_PACKING);
        drop(device);
        let calls = wanted.transport.take_recorded();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].request, wire::RECEIVER_MODE);
        assert_eq!(calls[0].value, wire::RECEIVER_MODE_OFF);
    }

    #[test]
    fn bad_rates_on_a_claimed_device_never_redirect_the_open() {
        let first = MockCandidate {
            missing_rates: true,
            ..MockCandidate::with_serial(42)
        };
        let next = MockCandidate::with_serial(7);
        for filter in [None, Some(42)] {
            let device =
                Device::open_matching([Ok(&first), Ok(&next)], filter).expect("first radio");
            assert!(matches!(
                device.try_samplerates(),
                Err(Error::InvalidSamplerateCount { count: 0 })
            ));
            let calls = first.transport.take_recorded();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].request, wire::GET_SAMPLERATES);
            drop(device);
            assert_eq!(first.transport.take_recorded(), []);
        }
        assert_eq!(next.reads.get(), 1);
        assert_eq!(next.claims.get(), 0);
    }

    #[test]
    fn listing_omits_all_copies_of_repeated_serials_in_scan_order() {
        let first = MockCandidate::with_serial(7);
        let last = MockCandidate::with_serial(3);
        let repeated = MockCandidate::with_serial(42);
        let repeated_again = MockCandidate::with_serial(42);
        let third = MockCandidate::with_serial(42);
        let zero = MockCandidate::with_serial(0);
        let scan = [&first, &repeated, &zero, &repeated_again, &last, &third];
        assert_eq!(list_serials(scan.map(Ok)), [7, 3]);
        for candidate in scan {
            assert_eq!(candidate.reads.get(), 1);
            assert_eq!(candidate.claims.get(), 0);
        }
    }

    #[test]
    fn malformed_descriptors_never_alias_a_valid_serial() {
        for text in [
            "XXXXXXXXXX0000000000000012",
            "AIRSPY SN:12ZZZZZZZZZZZZZZ",
            "AIRSPY SN:0000000000000012F",
            "AIRSPY SN:+000000000000012",
        ] {
            let target = MockCandidate::with_serial(0x12);
            let invalid = MockCandidate {
                descriptor: Some(serial::usb_string(text)),
                ..MockCandidate::default()
            };
            let scan = [&invalid, &target];
            assert_eq!(list_serials(scan.map(Ok)), [0x12], "{text:?}");
            assert!(matches!(
                Device::open_matching([Ok(&invalid)], Some(0x12)),
                Err(Error::NotFound)
            ));
            let _device = Device::open_matching(scan.map(Ok), Some(0x12)).expect("valid radio");
            assert_eq!(invalid.claims.get(), 0, "{text:?}");
            assert_eq!(target.claims.get(), 1);
        }
    }

    #[test]
    fn duplicate_matches_are_never_claimed_even_if_one_is_busy() {
        let first = MockCandidate {
            busy: true,
            ..MockCandidate::with_serial(0xab)
        };
        let second = MockCandidate {
            descriptor: Some(serial::usb_string("AIRSPY SN:00000000000000ab")),
            ..MockCandidate::with_serial(0xab)
        };
        for pair in [[&first, &second], [&second, &first]] {
            assert!(matches!(
                Device::open_matching(pair.map(Ok), Some(0xab)),
                Err(Error::AmbiguousSerial { serial: 0xab })
            ));
            assert_eq!(first.claims.get(), 0);
            assert_eq!(second.claims.get(), 0);
        }
    }

    #[test]
    fn unique_busy_match_returns_its_claim_error() {
        let busy = MockCandidate {
            busy: true,
            ..MockCandidate::with_serial(42)
        };
        let other = MockCandidate::with_serial(7);
        assert!(matches!(
            Device::open_matching([Ok(&busy), Ok(&other)], Some(42)),
            Err(Error::Busy)
        ));
        assert_eq!(busy.claims.get(), 1);
        assert_eq!(other.claims.get(), 0);
    }

    #[test]
    fn unknown_serial_never_claims_a_radio() {
        let other = MockCandidate::with_serial(7);
        assert!(matches!(
            Device::open_matching([Ok(&other)], Some(42)),
            Err(Error::NotFound)
        ));
        assert_eq!(other.claims.get(), 0);
    }
}
