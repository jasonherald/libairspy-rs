//! Exercise the public API with the real RX workers and a scripted transport.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use nusb::transfer::TransferError;

use super::idle_device;
use crate::commands::SampleType;
use crate::control::tests::mock_device;
use crate::transport::mock::{BulkRead, MockTransport, WriteCompletion::Full, wire};
use crate::{Device, Error, Result};

const WAIT: Duration = Duration::from_secs(5);

// airspy_open_exit releases interface 0 after the receiver shutdown
// attempt. These tests have no workers or other owners of the handle.
fn assert_released_after(transport: &Arc<MockTransport>, expected: &[(u8, u16)]) {
    let commands: Vec<_> = transport
        .take_recorded()
        .into_iter()
        .map(|call| (call.request, call.value))
        .collect();
    assert_eq!(commands, expected);
    let releases = transport.releases.lock().expect("release log");
    assert_eq!(releases.as_slice(), [(0, expected.len())]);
    assert_eq!(Arc::strong_count(transport), 1);
}

#[test]
fn flash_reads_release_after_off_even_on_disconnect() {
    for reply in [Ok(vec![42]), Err(TransferError::Disconnected)] {
        let (transport, device) = mock_device();
        let success = reply.is_ok();
        transport.script_reads(vec![reply]);
        let mut byte = [0];
        let result = device.spiflash_read(0, &mut byte);
        drop(device);
        assert_eq!(result.is_ok(), success);
        assert_released_after(
            &transport,
            &[
                (wire::SPIFLASH_READ, 0),
                (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
            ],
        );
    }
}

#[test]
fn broken_output_returns_after_receiver_off_and_interface_release() {
    use std::io::{self, Write};

    // The caller owns the radio until it returns the output error. Exercise
    // the real Device destructor without an explicit stop or drop.
    fn display_bytes(open: impl FnOnce() -> Device, mut out: impl Write) -> io::Result<()> {
        let device = open();
        let mut byte = [0];
        for address in 0..2 {
            device
                .spiflash_read(address, &mut byte)
                .expect("read flash");
            writeln!(out, "{}", byte[0])?;
        }
        Ok(())
    }

    let (transport, device) = mock_device();
    transport.script_reads(vec![Ok(vec![42]), Ok(vec![43])]);
    let (reader, writer) = io::pipe().expect("output pipe");
    drop(reader);
    let error = display_bytes(|| device, writer).expect_err("closed pipe");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_released_after(
        &transport,
        &[
            (wire::SPIFLASH_READ, 0),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
        ],
    );
}

#[test]
fn programming_outcome_and_final_off_failure_do_not_prevent_release() {
    let off = (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF);
    for fail_write in [false, true] {
        for fail_close in [false, true] {
            let (transport, mut device) = mock_device();
            device.stop_rx().expect("confirm OFF before programming");
            if fail_write {
                transport.script_writes(vec![Err(TransferError::Fault)]);
            }
            let result = device.spiflash_write(0, &[1]);
            if fail_close {
                transport.script_writes(vec![Err(TransferError::Disconnected)]);
            }
            drop(device);
            if fail_write {
                assert!(matches!(result, Err(Error::Transfer(TransferError::Fault))));
            } else {
                result.expect("program page");
            }
            assert_released_after(&transport, &[off, (wire::SPIFLASH_WRITE, 0), off]);
        }
    }
}

#[test]
fn failed_preflight_off_keeps_flash_locked_until_release() {
    let (transport, mut device) = mock_device();
    transport.script_writes(vec![Err(TransferError::Fault)]);
    assert!(device.stop_rx().is_err());
    assert_mutations_busy(&device);
    drop(device);
    let off = (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF);
    assert_released_after(&transport, &[off, off]);
}

#[test]
fn failed_rate_discovery_skips_only_the_automatic_off_after_programming() {
    let transport = Arc::new(MockTransport::default());
    transport.script_reads(vec![Err(TransferError::Fault)]);
    let mut device = Device::from_transport(transport.clone());
    assert!(device.try_samplerates().is_err());
    transport.take_recorded();
    assert_mutations_busy(&device);
    device.stop_rx().expect("explicit OFF for recovery");
    device.spiflash_erase().expect("firmware recovery");
    drop(device);
    assert_released_after(
        &transport,
        &[
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF),
            (wire::SPIFLASH_ERASE, 0),
        ],
    );
}

fn assert_mutations_busy(device: &Device) {
    assert!(matches!(device.spiflash_erase(), Err(Error::Busy)));
    assert!(matches!(device.spiflash_erase_sector(2), Err(Error::Busy)));
    assert!(matches!(device.spiflash_write(0, &[1]), Err(Error::Busy)));
}

#[test]
fn newly_opened_handle_needs_its_own_successful_off_before_mutation() {
    let (transport, mut device) = mock_device();
    assert_mutations_busy(&device);
    assert_eq!(transport.take_recorded(), []);
    transport.script_writes(vec![Err(TransferError::Fault)]);
    assert!(device.stop_rx().is_err());
    assert_mutations_busy(&device);
    device.stop_rx().expect("confirm OFF");
    device.spiflash_erase().expect("idle");
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 3);
    for off in &calls[..2] {
        assert_eq!(
            (off.request, off.value),
            (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
        );
    }
    assert_eq!(calls[2].request, wire::SPIFLASH_ERASE);

    drop(device);
    let reopened = transport.open_device();
    transport.take_recorded();
    assert_mutations_busy(&reopened);
    assert_eq!(transport.take_recorded(), []);
}

#[test]
fn active_rx_blocks_mutations_but_preserves_reads_and_validation() {
    let (transport, mut device) = mock_device();
    transport.script_bulk(vec![BulkRead::WaitForStop]);
    device.start_rx(|_| true).expect("start");
    transport.take_recorded();
    assert!(device.is_streaming());
    assert_mutations_busy(&device);
    assert!(matches!(
        device.spiflash_write(0, &[]),
        Err(Error::InvalidParam)
    ));
    assert!(matches!(
        device.spiflash_erase_sector(1),
        Err(Error::InvalidParam)
    ));
    assert_eq!(transport.take_recorded(), []);

    transport.script_reads(vec![Ok(vec![42])]);
    let mut byte = [0];
    device.spiflash_read(0, &mut byte).expect("read during RX");
    assert_eq!(byte, [42]);
    assert!(device.is_streaming());
    device.stop_rx().expect("stop");
    transport.take_recorded();

    device.spiflash_erase().expect("idle erase");
    device.spiflash_erase_sector(2).expect("idle sector erase");
    device.spiflash_write(0, &[1]).expect("idle write");
    let requests: Vec<_> = transport
        .take_recorded()
        .into_iter()
        .map(|c| c.request)
        .collect();
    assert_eq!(
        requests,
        [
            wire::SPIFLASH_ERASE,
            wire::SPIFLASH_ERASE_SECTOR,
            wire::SPIFLASH_WRITE
        ]
    );
}

#[test]
fn callback_stop_does_not_unlock_flash_while_automatic_off_is_in_flight() {
    let (transport, mut device) = mock_device();
    device.set_sample_type(SampleType::Raw).expect("raw");
    transport.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
    let usb = Arc::clone(&transport);
    let (tx, rx) = mpsc::channel();
    device
        .start_rx(move |_| {
            // Arm after RX setup so only the automatic OFF can reach the pause.
            tx.send(usb.pause_next_control()).expect("send pause");
            false
        })
        .expect("start");
    let (entered, resume) = rx.recv_timeout(WAIT).expect("callback");
    entered.recv_timeout(WAIT).expect("automatic OFF");
    assert!(!device.is_streaming());
    let calls = transport.take_recorded();
    let last = calls.last().expect("automatic OFF");
    assert_eq!(
        (last.request, last.value),
        (wire::RECEIVER_MODE, wire::RECEIVER_MODE_OFF)
    );
    assert_mutations_busy(&device);
    assert_eq!(transport.take_recorded(), []);

    resume.send(()).expect("finish OFF");
    device.stop_rx().expect("join workers");
    assert_eq!(transport.take_recorded(), []);
    device.spiflash_write(0, &[1]).expect("idle");
}

#[test]
fn failed_stop_blocks_mutations_even_after_join_until_off_succeeds() {
    let (transport, mut device) = mock_device();
    transport.script_bulk(vec![BulkRead::WaitForStop]);
    device.start_rx(|_| true).expect("start");
    transport.script_writes(vec![Err(TransferError::Fault)]);
    assert!(matches!(
        device.stop_rx(),
        Err(Error::Transfer(TransferError::Fault))
    ));
    assert!(device.stream_workers().is_none());
    transport.take_recorded();
    assert_mutations_busy(&device);
    assert_eq!(transport.take_recorded(), []);
    device.stop_rx().expect("retry OFF");
    device.spiflash_erase_sector(2).expect("idle");
}

#[test]
fn failed_rx_enable_requires_successful_rollback_or_stop() {
    for rollback in [Ok(Full), Err(TransferError::Stall)] {
        let failed = rollback.is_err();
        let (transport, mut device) = mock_device();
        transport.script_writes(vec![Ok(Full), Err(TransferError::Fault), rollback]);
        assert!(matches!(
            device.start_rx(|_| true),
            Err(Error::Transfer(TransferError::Fault))
        ));
        transport.take_recorded();
        if failed {
            assert_mutations_busy(&device);
            assert_eq!(transport.take_recorded(), []);
            device.stop_rx().expect("retry OFF");
        }
        device.spiflash_write(0, &[1]).expect("confirmed OFF");
    }
}

#[test]
fn flash_transfer_errors_release_the_device_for_another_request() {
    let (transport, device) = idle_device();
    transport.script_writes(vec![Err(TransferError::Fault)]);
    assert!(matches!(
        device.spiflash_write(0, &[1]),
        Err(Error::Transfer(TransferError::Fault))
    ));
    transport.script_reads(vec![Ok(vec![42])]);
    let mut byte = [0];
    device
        .spiflash_read(0, &mut byte)
        .expect("read after failure");
    assert_eq!(byte, [42]);
    assert_eq!(transport.take_recorded().len(), 2);
}

#[test]
fn poisoned_flash_lock_fails_closed() {
    let (transport, device) = idle_device();
    let lock = &device.flash_lock;
    let result = std::panic::catch_unwind(|| {
        let _guard = lock.lock().expect("initial lock");
        std::panic::resume_unwind(Box::new("interrupted flash operation"));
    });
    assert!(result.is_err());
    assert!(matches!(device.spiflash_erase(), Err(Error::Thread)));
    assert!(matches!(
        device.spiflash_read(0, &mut [0]),
        Err(Error::Thread)
    ));
    assert_eq!(transport.take_recorded(), []);
}

#[test]
fn only_one_flash_request_per_device_can_reach_usb_at_a_time() {
    type Operation = fn(&Device) -> Result<()>;
    let operations: [(u8, Operation); 4] = [
        (wire::SPIFLASH_ERASE, Device::spiflash_erase),
        (wire::SPIFLASH_ERASE_SECTOR, |d| d.spiflash_erase_sector(2)),
        (wire::SPIFLASH_WRITE, |d| d.spiflash_write(0, &[1])),
        (wire::SPIFLASH_READ, |d| d.spiflash_read(0, &mut [0])),
    ];
    for (request, operation) in operations {
        let (transport, device) = idle_device();
        let (_, other) = idle_device();
        transport.script_reads(vec![Ok(vec![1])]);
        std::thread::scope(|scope| {
            let (entered, resume) = transport.pause_next_control();
            let first = scope.spawn(|| operation(&device));
            entered.recv_timeout(WAIT).expect("first request");
            assert_mutations_busy(&device);
            let mut byte = [42];
            assert!(matches!(
                device.spiflash_read(0, &mut byte),
                Err(Error::Busy)
            ));
            assert_eq!(byte, [42]);
            let calls = transport.take_recorded();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].request, request);
            other.spiflash_write(0, &[1]).expect("independent device");
            resume.send(()).expect("release");
            first
                .join()
                .expect("worker")
                .expect("first request completes");
        });
        device.spiflash_write(0, &[1]).expect("lock released");
    }
}
