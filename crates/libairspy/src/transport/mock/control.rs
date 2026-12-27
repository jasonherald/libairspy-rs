//! Script and record control transfers through the mock transport.

use super::{MockTransport, Pause, wire};
use crate::error::{Error, Result};
use nusb::transfer::{ControlIn, ControlOut, ControlType, Direction, Recipient, TransferError};
use std::sync::mpsc;
use std::time::Duration;

/// One recorded control transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ControlCall {
    pub(crate) request_type: u8,
    pub(crate) request: u8,
    pub(crate) value: u16,
    pub(crate) index: u16,
    /// Payload written (OUT) or buffer length requested (IN).
    pub(crate) data: Vec<u8>,
    pub(crate) timeout: Duration,
}

/// Observe the actual nusb fields independently of the expected wire bytes.
/// USB SETUP bmRequestType has direction in bit 7, type in bits 6..5
/// and recipient in bits 4..0. nusb's packet encoder is private.
fn request_type(direction: Direction, kind: ControlType, recipient: Recipient) -> u8 {
    const TYPE_SHIFT: u8 = 5;
    direction as u8 | ((kind as u8) << TYPE_SHIFT) | recipient as u8
}

/// nusb reports success or an error for OUT transfers. Only synthetic
/// contract tests can return a short write or a nonzero count for an
/// empty receiver-mode command.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteCompletion {
    Full,
    SyntheticLength(usize),
}

pub(super) type ReadReply = core::result::Result<Vec<u8>, TransferError>;
pub(super) type WriteReply = core::result::Result<WriteCompletion, TransferError>;

impl MockTransport {
    /// Report a complete R2 table and confirm unpacked mode.
    pub(crate) fn open_device(self: &std::sync::Arc<Self>) -> crate::Device {
        self.open_with_packing(vec![Ok(vec![0])])
    }

    /// Let packing tests specify the responses after rate discovery.
    pub(crate) fn open_with_packing(
        self: &std::sync::Arc<Self>,
        responses: Vec<ReadReply>,
    ) -> crate::Device {
        let mut reads = vec![
            Ok(2_u32.to_le_bytes().to_vec()),
            Ok(wire::R2_SAMPLERATES
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect()),
        ];
        reads.extend(responses);
        self.script_reads(reads);
        crate::Device::from_transport(self.clone())
    }

    /// Queue OUT completions in order. Unscripted writes succeed in full.
    pub(crate) fn script_writes(&self, responses: Vec<WriteReply>) {
        *self.write_responses.lock().expect("mock lock") = responses.into();
    }

    /// Queue scripted responses for control READS (consumed FIFO).
    /// Unscripted reads fail with `Disconnected` so missing
    /// expectations surface loudly; `Ok` bytes fill the caller's
    /// buffer.
    pub(crate) fn script_reads(&self, responses: Vec<ReadReply>) {
        *self.read_responses.lock().expect("mock lock") = responses.into();
    }

    /// Say how long the radio takes to answer each control transfer, in
    /// order. A transfer that allows less time fails with `Cancelled`, as
    /// nusb reports a timeout, and uses up no scripted reply. Transfers
    /// beyond the script are answered at once.
    pub(crate) fn script_latencies(&self, latencies: Vec<Duration>) {
        *self.latencies.lock().expect("mock lock") = latencies.into();
    }

    /// Drain the recorded calls (e.g. to discard construction-time
    /// traffic before the assertion window).
    pub(crate) fn take_recorded(&self) -> Vec<ControlCall> {
        std::mem::take(&mut *self.calls.lock().expect("mock lock"))
    }

    /// Pause one control transfer after recording it. The test can
    /// inspect the log and attempt competing requests while it waits.
    pub(crate) fn pause_next_control(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        Pause::arm(&self.pause)
    }

    fn record_control(&self, call: ControlCall) {
        self.calls.lock().expect("mock lock").push(call);
        Pause::wait(&self.pause);
    }

    fn answer_within(&self, timeout: Duration) -> Result<()> {
        let latency = self.latencies.lock().expect("mock lock").pop_front();
        match latency {
            Some(latency) if latency > timeout => Err(TransferError::Cancelled.into()),
            _ => Ok(()),
        }
    }

    fn next_write_response(&self) -> Option<WriteReply> {
        self.write_responses.lock().expect("mock lock").pop_front()
    }

    fn next_read_response(&self) -> Option<ReadReply> {
        self.read_responses.lock().expect("mock lock").pop_front()
    }

    pub(super) fn record_write(&self, request: ControlOut<'_>, timeout: Duration) -> Result<usize> {
        self.record_control(ControlCall {
            request_type: request_type(Direction::Out, request.control_type, request.recipient),
            request: request.request,
            value: request.value,
            index: request.index,
            data: request.data.to_vec(),
            timeout,
        });
        self.answer_within(timeout)?;
        match self.next_write_response().transpose()? {
            None | Some(WriteCompletion::Full) => Ok(request.data.len()),
            Some(WriteCompletion::SyntheticLength(count)) => Ok(count),
        }
    }

    pub(super) fn record_read(&self, request: ControlIn, timeout: Duration) -> Result<Vec<u8>> {
        self.record_control(ControlCall {
            request_type: request_type(Direction::In, request.control_type, request.recipient),
            request: request.request,
            value: request.value,
            index: request.index,
            data: vec![0; usize::from(request.length)],
            timeout,
        });
        self.answer_within(timeout)?;
        // Unscripted reads fail so missing test expectations are visible.
        self.next_read_response()
            .unwrap_or(Err(TransferError::Disconnected))
            .map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::UsbTransport;

    #[test]
    fn recording_uses_the_supplied_type_and_recipient() {
        // Synthetic non-Airspy requests detect a mock that substitutes
        // vendor/device defaults. They never reach a real interface.
        let usb = MockTransport::default();
        let timeout = Duration::from_millis(17);
        let write = ControlOut {
            control_type: ControlType::Class,
            recipient: Recipient::Interface,
            request: 1,
            value: 2,
            index: 3,
            data: &[4, 5],
        };
        let read = ControlIn {
            control_type: ControlType::Standard,
            recipient: Recipient::Endpoint,
            request: 6,
            value: 7,
            index: 8,
            length: 9,
        };
        assert_eq!(usb.write_control(write, timeout).expect("write"), 2);
        assert!(matches!(
            usb.read_control(read, timeout),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].request_type, 0x21); // OUT | CLASS | INTERFACE
        assert_eq!(calls[1].request_type, 0x82); // IN | STANDARD | ENDPOINT
        assert_eq!(calls[1].data.len(), 9);
        assert!(calls.iter().all(|call| call.timeout == timeout));
    }
}
