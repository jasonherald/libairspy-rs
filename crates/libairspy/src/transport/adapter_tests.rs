//! Exercise the production adapter before nusb submits anything to USB.

use super::*;
use crate::Error;
use nusb::transfer::{ControlType, Recipient};
use std::sync::OnceLock;

// Deliberately unlike Airspy vendor requests. Substituting device defaults
// or the usual timeout in the adapter must fail these tests.
const OUT: ControlOut<'static> = ControlOut {
    control_type: ControlType::Class,
    recipient: Recipient::Interface,
    request: 0xA1,
    value: 0x1234,
    index: 0x5678,
    data: &[1, 2, 3],
};
const IN: ControlIn = ControlIn {
    control_type: ControlType::Standard,
    recipient: Recipient::Endpoint,
    request: 0xB2,
    value: 0xABCD,
    index: 0x4321,
    length: 0x100,
};

struct Probe {
    reply: ControlResult<()>,
    sent: OnceLock<Duration>,
    received: OnceLock<Duration>,
    bulk: OnceLock<u8>,
}

impl InterfaceIo for Probe {
    fn send(&self, request: ControlOut<'_>, timeout: Duration) -> ControlResult<()> {
        self.sent.set(timeout).expect("only one OUT");
        assert_eq!(request.control_type, OUT.control_type);
        assert_eq!(request.recipient, OUT.recipient);
        assert_eq!(request.request, OUT.request);
        assert_eq!(request.value, OUT.value);
        assert_eq!(request.index, OUT.index);
        assert_eq!(request.data, OUT.data);
        self.reply
    }

    fn receive(&self, request: ControlIn, timeout: Duration) -> ControlResult<Vec<u8>> {
        self.received.set(timeout).expect("only one IN");
        assert_eq!(request.control_type, IN.control_type);
        assert_eq!(request.recipient, IN.recipient);
        assert_eq!(request.request, IN.request);
        assert_eq!(request.value, IN.value);
        assert_eq!(request.index, IN.index);
        assert_eq!(request.length, IN.length);
        self.reply.map(|()| vec![7, 8])
    }

    fn bulk_in(&self, address: u8) -> Result<nusb::Endpoint<Bulk, In>> {
        self.bulk.set(address).expect("only one bulk open");
        Err(Error::Unsupported)
    }
}

fn adapter(reply: ControlResult<()>) -> NusbTransport<Probe> {
    NusbTransport {
        interface: Probe {
            reply,
            sent: OnceLock::new(),
            received: OnceLock::new(),
            bulk: OnceLock::new(),
        },
    }
}

#[test]
fn nusb_clear_halt_propagates_endpoint_open_errors() {
    let usb = adapter(Ok(()));
    assert!(matches!(usb.clear_halt(0x83), Err(Error::Unsupported)));
    assert_eq!(usb.interface.bulk.get(), Some(&0x83));
    assert!(usb.interface.sent.get().is_none());
    assert!(usb.interface.received.get().is_none());
}

#[test]
fn nusb_forwards_out_and_reports_full_length_or_the_original_error() {
    let timeout = Duration::from_millis(17);
    let usb = adapter(Ok(()));
    assert_eq!(
        usb.write_control(OUT, timeout).expect("OUT"),
        OUT.data.len()
    );
    assert_eq!(usb.interface.sent.get(), Some(&timeout));
    assert!(usb.interface.bulk.get().is_none());

    let usb = adapter(Err(TransferError::Stall));
    assert!(matches!(
        usb.write_control(OUT, timeout),
        Err(Error::Transfer(TransferError::Stall))
    ));
    assert_eq!(usb.interface.sent.get(), Some(&timeout));
}

#[test]
fn nusb_forwards_in_and_preserves_short_data_or_the_original_error() {
    let timeout = Duration::from_millis(29);
    let usb = adapter(Ok(()));
    assert_eq!(usb.read_control(IN, timeout).expect("IN"), [7, 8]);
    assert_eq!(usb.interface.received.get(), Some(&timeout));
    assert!(usb.interface.bulk.get().is_none());

    let usb = adapter(Err(TransferError::Disconnected));
    assert!(matches!(
        usb.read_control(IN, timeout),
        Err(Error::Transfer(TransferError::Disconnected))
    ));
    assert_eq!(usb.interface.received.get(), Some(&timeout));
}
