//! Discover radios lazily and claim only the selected interface.
//! The scan operates on opened candidates so it can run against
//! test doubles without accessing the host USB bus.

mod location;
mod serial;
mod verified;

use std::collections::HashSet;
use std::sync::Arc;

use nusb::{GetDescriptorError, MaybeFuture as _};

use super::{AIRSPY_USB_PID, AIRSPY_USB_VID, Device, USB_INTERFACE, serial_filter};
use crate::error::{Error, Result};
use crate::transport::{NusbTransport, UsbTransport};

pub use location::{RadioRole, UsbLocation};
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
    /// `Err` if the read fails in transit. `Ok(None)` if the radio has no
    /// serial descriptor.
    fn serial_descriptor(&self) -> Result<Option<Vec<u8>>>;
    fn claim(self) -> Result<Arc<dyn UsbTransport>>;

    /// The serial for a verified open, which reports a failed read.
    /// `Ok(None)` if the descriptor is absent, malformed or zero.
    fn read_serial(&self) -> Result<Option<u64>> {
        Ok(self.serial_descriptor()?.as_deref().and_then(serial::parse))
    }

    /// The serial for a best-effort scan, which skips a radio that it
    /// cannot read.
    fn serial(&self) -> Option<u64> {
        self.read_serial().ok().flatten()
    }
}

/// One Airspy of a scan: where enumeration found it, and the result of
/// opening it.
type Scanned<C> = (UsbLocation, Result<C>);

/// Enumeration errors apply to the whole scan.
fn airspy_infos() -> Result<impl Iterator<Item = nusb::DeviceInfo>> {
    // Keep even accidental calls in library unit tests off the host USB
    // bus. The ignored integration tests link the regular library.
    if cfg!(test) {
        return Err(Error::Unsupported);
    }
    Ok(nusb::list_devices()
        .wait()?
        .filter(|info| info.vendor_id() == AIRSPY_USB_VID && info.product_id() == AIRSPY_USB_PID))
}

fn open(info: &nusb::DeviceInfo) -> Result<nusb::Device> {
    info.open().wait().map_err(Error::from)
}

/// Open each matching device lazily so a failed open only affects that
/// candidate and the scan can stop early for an unfiltered open.
fn airspy_devices() -> Result<impl Iterator<Item = Result<nusb::Device>>> {
    Ok(airspy_infos()?.map(|info| open(&info)))
}

/// The same lazy scan for a verified open, which names the radio that
/// stopped it.
fn located_airspy_devices() -> Result<impl Iterator<Item = Scanned<nusb::Device>>> {
    Ok(airspy_infos()?.map(|info| {
        let radio = UsbLocation::from_enumeration(
            info.bus_id(),
            info.device_address(),
            info.serial_number(),
        );
        (radio, open(&info))
    }))
}

/// Read an Airspy's serial the way the C library does
/// (`airspy_list_devices` / `airspy_open_sn`): open the device and read
/// its serial *string descriptor*, rather than trusting nusb's
/// enumeration-time [`nusb::DeviceInfo::serial_number`], which can be `None`
/// even for a present device — dropping a supported Airspy and making
/// `open_serial` return `NotFound` (issue #75, finding #1).
///
/// Returns `Ok(None)` when the device has no serial descriptor index, and
/// `Err` when the read fails in transit, for example because it timed out
/// or the radio was unplugged.
///
/// [`nusb::DeviceInfo::serial_number`]: https://docs.rs/nusb/0.2.10/nusb/struct.DeviceInfo.html#method.serial_number
fn read_serial_descriptor(device: &nusb::Device) -> Result<Option<Vec<u8>>> {
    // C only reads when iSerialNumber > 0.
    let Some(index) = device.device_descriptor().serial_number_string_index() else {
        return Ok(None);
    };
    // libusb_get_string_descriptor_ascii reads the language-ID table and
    // uses the first entry; fall back to US English (the Airspy firmware's
    // language) if that query fails or is empty.
    let language_id = device
        .get_string_descriptor_supported_languages(DESCRIPTOR_TIMEOUT)
        .wait()
        .ok()
        .and_then(|mut langs| langs.next())
        .unwrap_or(nusb::descriptors::language_id::US_ENGLISH);
    let read = device
        .get_descriptor(
            serial::STRING_DESCRIPTOR,
            index.get(),
            language_id,
            DESCRIPTOR_TIMEOUT,
        )
        .wait();
    match read {
        Ok(descriptor) => Ok(Some(descriptor)),
        Err(GetDescriptorError::Transfer(status)) => Err(Error::Transfer(status)),
        // nusb's other failure is a reply that is not a descriptor.
        Err(GetDescriptorError::InvalidDescriptor) => Ok(None),
    }
}

impl Candidate for nusb::Device {
    fn serial_descriptor(&self) -> Result<Option<Vec<u8>>> {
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
/// USB enumeration errors fail the scan. Individual open failures and
/// missing, unreadable, malformed or zero serials are skipped. Every copy
/// of a duplicate serial is omitted. A valid descriptor contains exactly
/// `AIRSPY SN:` and 16 ASCII hex digits, with either case allowed.
/// This best-effort scan does not claim interfaces or verify board IDs,
/// so a listed radio may be busy and an empty list need not mean absence.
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

// A later success wins. If every attempt fails, preserve the first
// failure intact, including the underlying USB kind and OS error code.
fn first_available<T, E>(
    attempts: impl IntoIterator<Item = std::result::Result<T, E>>,
    absent: E,
) -> std::result::Result<T, E> {
    let mut first_error = None;
    for attempt in attempts {
        match attempt {
            Ok(value) => return Ok(value),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or(absent))
}

impl Device {
    /// Open the first available Airspy (`airspy_open`).
    ///
    /// Returns [`Error::NotFound`] if no Airspy was enumerated. If all
    /// candidates fail, returns the first open, configuration or interface
    /// claim error. [`Error::Usb`] retains the underlying USB error.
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

    /// Open available radios in one pass, without filtering by serial.
    ///
    /// Opens the first radio immediately, with the same error behavior
    /// as [`Device::open`]. Advancing the iterator claims further radios
    /// from the same scan, skipping those that cannot be opened or claimed.
    /// Dropping the iterator leaves unvisited candidates untouched.
    pub fn open_available() -> Result<impl Iterator<Item = Self>> {
        Self::available(airspy_devices()?)
    }

    fn available<C: Candidate>(
        candidates: impl IntoIterator<Item = Result<C>>,
    ) -> Result<impl Iterator<Item = Self>> {
        let mut attempts = candidates.into_iter().map(Self::claim_candidate);
        let first = first_available(&mut attempts, Error::NotFound)?;
        Ok(std::iter::once(first).chain(attempts.flatten()))
    }

    fn claim_candidate(candidate: Result<impl Candidate>) -> Result<Self> {
        candidate?.claim().map(Self::from_transport)
    }

    /// Open the Airspy with the given USB serial number (`airspy_open_sn`).
    /// This uses the same rate checks and unpacked default as [`Device::open`].
    ///
    /// Zero opens the first available device, as in the C library.
    /// A nonzero request follows the descriptor rules of [`list_devices`].
    /// Unopened or unidentified candidates cannot be attributed to this
    /// serial. Without a readable match, returns [`Error::NotFound`].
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
        let devices = candidates.into_iter();
        if let Some(wanted) = serial_number {
            // Keep the original handle. Reopening by serial after scanning
            // would allow a hotplug to redirect the claim.
            let mut matches = devices
                .flatten()
                .filter(|device| device.serial() == Some(wanted));
            let target = matches.next().ok_or(Error::NotFound)?;
            if matches.next().is_some() {
                return Err(Error::AmbiguousSerial { serial: wanted });
            }
            return target.claim().map(Self::from_transport);
        }
        first_available(devices.map(Self::claim_candidate), Error::NotFound)
    }
}

#[cfg(test)]
mod tests {
    mod reports;
    mod selection;

    use super::*;
    use crate::transport::mock::{MockTransport, wire};
    use nusb::transfer::TransferError;
    use std::cell::Cell;

    #[test]
    fn library_unit_tests_block_physical_discovery() {
        // Check the boundary itself. No candidate is opened even if this
        // guard regresses, because opening requires advancing the iterator.
        assert!(matches!(airspy_devices(), Err(Error::Unsupported)));

        // Only exercise the public entry points after verifying the guard.
        // A scan-wide error must never become an empty list or NotFound.
        assert!(matches!(list_devices(), Err(Error::Unsupported)));
        assert!(matches!(Device::open(), Err(Error::Unsupported)));
        assert!(matches!(Device::open_serial(42), Err(Error::Unsupported)));
        assert!(matches!(Device::open_available(), Err(Error::Unsupported)));
    }

    // Physical discovery belongs in tests/device.rs. Record descriptor
    // reads and claim attempts separately from the transport's USB traffic.
    #[derive(Default)]
    struct MockCandidate {
        descriptor: Option<Vec<u8>>,
        /// The serial descriptor read fails in transit with this status.
        read_failure: Option<TransferError>,
        board_reply: Option<Vec<u8>>,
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
                board_reply: Some(Self::identity_bytes(serial)),
                ..Self::default()
            }
        }

        /// A radio that is unplugged while its serial descriptor is read.
        fn failing_read(serial: u64) -> Self {
            Self {
                read_failure: Some(TransferError::Disconnected),
                ..Self::with_serial(serial)
            }
        }

        fn identity_bytes(serial: u64) -> Vec<u8> {
            // Two part ID words and two unused serial words precede
            // the high and low serial words on the wire.
            let mut raw = vec![0; 16];
            let bytes = serial.to_le_bytes();
            raw.extend_from_slice(&bytes[4..]);
            raw.extend_from_slice(&bytes[..4]);
            raw
        }
    }

    impl Candidate for &MockCandidate {
        fn serial_descriptor(&self) -> Result<Option<Vec<u8>>> {
            self.reads.set(self.reads.get() + 1);
            match self.read_failure {
                Some(status) => Err(Error::Transfer(status)),
                None => Ok(self.descriptor.clone()),
            }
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
            if let Some(raw) = &self.board_reply {
                reads.push(Ok(raw.clone()));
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
        let failing = MockCandidate::failing_read(9);
        let last = MockCandidate::with_serial(7);
        let scan = [
            Ok(&first),
            Err(Error::Busy),
            Ok(&unreadable),
            Ok(&failing),
            Ok(&last),
        ];
        assert_eq!(list_serials(scan), [42, 7]);
        for candidate in [&first, &unreadable, &failing, &last] {
            assert_eq!(candidate.reads.get(), 1);
            assert_eq!(candidate.claims.get(), 0);
        }
    }

    #[test]
    fn permission_denial_keeps_its_kind_when_no_attempt_succeeds() {
        // nusb::Error has private constructors. Inject the actual USB kinds
        // into the same selection logic without touching the host USB bus.
        use nusb::ErrorKind::{Busy, NotFound, PermissionDenied};
        let denied = Err::<(), _>(PermissionDenied);
        assert_eq!(first_available([denied], NotFound), denied);
        assert_eq!(first_available([denied, Err(Busy)], NotFound), denied);
        assert_eq!(first_available([denied, Ok(())], NotFound), Ok(()));
    }

    #[test]
    fn unfiltered_open_and_inventory_preserve_the_first_open_or_claim_error() {
        let busy = MockCandidate {
            busy: true,
            ..MockCandidate::default()
        };
        assert!(matches!(
            Device::open_matching([Err(Error::Other), Ok(&busy)], None),
            Err(Error::Other)
        ));
        assert!(matches!(
            Device::open_matching([Ok(&busy), Err(Error::Other)], None),
            Err(Error::Busy)
        ));
        assert!(matches!(
            Device::available([Err(Error::Other), Ok(&busy)]),
            Err(Error::Other)
        ));
        assert!(matches!(
            Device::available([Ok(&busy), Err(Error::Other)]),
            Err(Error::Busy)
        ));
        assert_eq!(busy.claims.get(), 4);
        assert_eq!(busy.reads.get(), 0);
    }

    #[test]
    fn inventory_uses_one_lazy_scan_and_skips_unavailable_radios() {
        let first = MockCandidate::default();
        let busy = MockCandidate {
            busy: true,
            ..MockCandidate::default()
        };
        let last = MockCandidate::default();
        let scan = [Err(Error::Other), Ok(&first), Ok(&busy), Ok(&last)];
        // Each item pulled from the real scan opens a USB device, even
        // before a claim. Counting claims alone misses eager opens.
        let opens = Cell::new(0);
        let scan = scan.into_iter().inspect(|_| opens.set(opens.get() + 1));
        let mut devices = Device::available(scan).expect("at least one radio");
        assert_eq!(opens.get(), 2);
        assert_eq!(first.claims.get(), 1);
        let _one = devices.next().expect("first radio");
        assert_eq!(opens.get(), 2);
        assert_eq!(busy.claims.get(), 0);
        assert_eq!(last.claims.get(), 0);
        let _two = devices.next().expect("last radio");
        assert_eq!(opens.get(), 4);
        assert!(devices.next().is_none());
        for radio in [&first, &busy, &last] {
            assert_eq!(radio.claims.get(), 1);
            assert_eq!(radio.reads.get(), 0);
        }
        assert!(matches!(Device::available([Ok(&busy)]), Err(Error::Busy)));
        assert!(matches!(
            Device::available::<&MockCandidate>([]),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn dropping_inventory_leaves_later_radios_unopened() {
        let first = MockCandidate::default();
        let later = MockCandidate::default();
        let mut scan = [Ok(&first), Ok(&later)].into_iter();
        let mut devices = Device::available(&mut scan).expect("first radio");
        let _one = devices.next().expect("first radio");
        drop(devices);
        assert_eq!(scan.len(), 1);
        assert_eq!(later.claims.get(), 0);
    }

    #[test]
    fn unfiltered_open_skips_failures_without_reading_serials() {
        let busy = MockCandidate {
            busy: true,
            ..MockCandidate::default()
        };
        let available = MockCandidate::default();
        let later = MockCandidate::default();
        let scan = [Err(Error::Other), Ok(&busy), Ok(&available), Ok(&later)];
        let device = Device::open_matching(scan, None).expect("first available radio");
        assert_eq!(later.claims.get(), 0);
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
            Device::open_matching([Err(Error::Other), Ok(&busy), Ok(&other)], Some(42)),
            Err(Error::Busy)
        ));
        assert_eq!(busy.claims.get(), 1);
        assert_eq!(other.claims.get(), 0);
    }

    #[test]
    fn unknown_serial_never_claims_a_radio() {
        let other = MockCandidate::with_serial(7);
        let unreadable = MockCandidate::default();
        // Its descriptor holds the wanted serial, but the read fails.
        let failing = MockCandidate::failing_read(42);
        let scan = [Err(Error::Busy), Ok(&other), Ok(&unreadable), Ok(&failing)];
        assert!(matches!(
            Device::open_matching(scan, Some(42)),
            Err(Error::NotFound)
        ));
        for candidate in [&other, &unreadable, &failing] {
            assert_eq!(candidate.claims.get(), 0);
        }
    }
}
