//! The `test-util` feature as a dependent crate sees it. These tests use
//! only the public API, so they also prove that the facade is enough to
//! exercise a [`Device`] without hardware.
//!
//! ```sh
//! cargo test -p libairspy-rs --features test-util --test test_util
//! ```

use std::sync::mpsc;
use std::time::{Duration, Instant};

use libairspy_rs::commands::{Command, SampleType};
use libairspy_rs::reader::{OwnedTransfer, SampleBlock};
use libairspy_rs::test_util::{SimulatedRadio, VendorRequest};
use libairspy_rs::{Device, Error, ErrorKind, RxRetryCause, RxStopReason, TransferError};

/// A scripted block arrives at once. This only bounds a broken test.
const WAIT: Duration = Duration::from_secs(5);

/// Longer than every wait of one test together.
const BLOCKED: Duration = Duration::from_secs(30);

const SERIAL: u64 = 0x1234_5678_90AB_CDEF;

/// `AIRSPY_RECEIVER_MODE` carries the mode in wValue, 0 for off
/// (`airspy_set_receiver_mode` in airspy.c).
const RECEIVER_OFF: u16 = 0;

/// The bias tee is GPIO port 1, pin 13 (`airspy_set_rf_bias` in
/// airspy.c). The request carries the level in wValue and
/// `port << 5 | pin` in wIndex, here 45.
const BIAS_TEE_ON: (u16, u16) = (1, (1 << 5) + 13);

/// Run a test that waits on the driver's workers. If it blocks, fail it
/// and let the other tests finish.
fn bounded(test: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        test();
        done.send(()).expect("test owner");
    });
    assert_ne!(
        finished.recv_timeout(BLOCKED),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the test blocked"
    );
    thread.join().expect("test");
}

/// Everything that the callback sent until the driver dropped it, which
/// it does when the stream has ended.
fn until_the_stream_ends<T>(received: &mpsc::Receiver<T>) -> Vec<T> {
    let mut items = Vec::new();
    loop {
        match received.recv_timeout(WAIT) {
            Ok(item) => items.push(item),
            Err(end) => {
                assert_eq!(end, mpsc::RecvTimeoutError::Disconnected);
                return items;
            }
        }
    }
}

/// The bytes of a block received as [`SampleType::Raw`], or none.
fn raw_bytes(transfer: OwnedTransfer) -> Vec<u8> {
    match transfer.samples {
        SampleBlock::Raw(bytes) => bytes,
        _ => Vec::new(),
    }
}

/// The channels, the discarded blocks and the measured blocks of the
/// scan tests.
const CHANNELS: [u32; 2] = [100_000_000, 101_000_000];
const SETTLE: usize = 1;
const DWELL: usize = 2;

/// The scan loop of the example on `BlockIter::device`, copied so that
/// the tests run what the documentation shows.
fn scan(
    device: &mut Device,
    channels: &[u32],
    settle: usize,
    dwell: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut blocks = device.rx_blocks()?;
    for &freq_hz in channels {
        blocks.device().set_freq(freq_hz)?;
        let mut measured = 0;
        for block in blocks.by_ref().skip(settle).take(dwell) {
            // The example measures `block.samples` here.
            drop(block);
            measured += 1;
        }
        if measured < dwell {
            // RX ended early. Report why, and not a complete scan.
            let end = blocks.rx_termination();
            return Err(format!("RX ended at {freq_hz} Hz: {end:?}").into());
        }
    }
    Ok(())
}

/// Wait until the stream has ended by itself.
fn wait_for_the_end(device: &Device) {
    let started = Instant::now();
    while device.is_streaming() {
        assert!(started.elapsed() < WAIT, "the stream did not end");
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_opens_without_hardware_and_reports_the_simulated_identity() {
        let radio = SimulatedRadio::builder()
            .serial(SERIAL)
            .samplerates([6_000_000, 3_000_000])
            .build();
        assert_eq!(radio.serial(), SERIAL);
        let device = radio.open();
        assert_eq!(device.samplerates(), [6_000_000, 3_000_000]);
        let [_, _, high, low] = device.partid_serialno().expect("identity").serial_no;
        assert_eq!((u64::from(high) << 32) | u64::from(low), SERIAL);
        let version = device.version_string().expect("version");
        assert!(version.starts_with("AirSpy NOS "), "{version}");

        let custom = SimulatedRadio::builder().version("AirSpy NOS v9").build();
        assert_eq!(
            custom.open().version_string().expect("version"),
            "AirSpy NOS v9"
        );
    }

    #[test]
    fn the_driver_validates_the_simulated_rate_table() {
        let device = SimulatedRadio::builder().samplerates([]).build().open();
        assert!(matches!(
            device.try_samplerates(),
            Err(Error::InvalidSamplerateCount { count: 0 })
        ));
    }

    #[test]
    fn the_default_radio_is_an_r2() {
        let device = SimulatedRadio::r2().open();
        assert_eq!(device.samplerates(), [10_000_000, 2_500_000]);
        assert_eq!(device.board_id().expect("board"), 0);
    }

    #[test]
    fn scripted_blocks_reach_the_callback_and_rx_stops_cleanly() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            device.set_sample_type(SampleType::Raw).expect("raw");
            let (blocks, received) = mpsc::channel();
            device
                .start_rx(move |transfer| blocks.send(OwnedTransfer::from(transfer)).is_ok())
                .expect("start");

            // Nothing arrives until the test queues a block.
            assert!(received.recv_timeout(Duration::from_millis(50)).is_err());
            radio.queue_blocks(2);
            radio.queue_filled_block(0xAB);
            for fill in [0, 0, 0xAB] {
                let transfer = received.recv_timeout(WAIT).expect("block");
                assert_eq!(transfer.sample_type, SampleType::Raw);
                assert_eq!(transfer.dropped_samples, 0);
                let bytes = raw_bytes(transfer);
                assert!(!bytes.is_empty() && bytes.iter().all(|&byte| byte == fill));
            }
            assert_eq!(radio.queued_blocks(), 0);
            assert!(device.is_streaming());

            device.stop_rx().expect("stop");
            assert!(!device.is_streaming());
            let report = device.rx_termination().expect("report");
            assert_eq!(report.reason, RxStopReason::Requested);
            assert_eq!(report.dropped_samples, Some(0));
            assert!(!report.worker_panicked && !report.drain_timed_out);
        });
    }

    #[test]
    fn a_whole_script_queued_before_the_start_is_delivered_in_order() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            device.set_sample_type(SampleType::Raw).expect("raw");
            // More blocks than the driver can hold, taken slower than the
            // radio can send them, and then the radio is unplugged.
            radio.queue_blocks(20);
            for fill in 1..=20 {
                radio.queue_filled_block(fill);
            }
            radio.fail_stream(TransferError::Disconnected);
            assert_eq!(radio.queued_blocks(), 40);
            let (blocks, received) = mpsc::channel();
            device
                .start_rx(move |transfer| {
                    std::thread::sleep(Duration::from_millis(1));
                    blocks.send(OwnedTransfer::from(transfer)).is_ok()
                })
                .expect("start");

            let fills: Vec<_> = until_the_stream_ends(&received)
                .into_iter()
                .map(|transfer| raw_bytes(transfer).first().copied())
                .collect();
            let queued: Vec<_> = std::iter::repeat_n(0, 20).chain(1..=20).map(Some).collect();
            assert_eq!(fills, queued);
            let report = device.rx_termination().expect("report");
            assert_eq!(
                report.reason,
                RxStopReason::Transfer(TransferError::Disconnected)
            );
            device.stop_rx().expect("stop");
            let report = device.rx_termination().expect("report");
            assert_eq!(report.dropped_samples, Some(0));
        });
    }

    #[test]
    fn the_blocking_iterator_pulls_a_script_and_ends_with_the_stream() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            radio.queue_blocks(3);
            radio.fail_stream(TransferError::Disconnected);
            let mut blocks = device.rx_blocks().expect("blocks");
            assert_eq!(blocks.by_ref().count(), 3);
            let report = blocks.rx_termination().expect("report");
            assert_eq!(
                report.reason,
                RxStopReason::Transfer(TransferError::Disconnected)
            );
            drop(blocks);

            // The same radio serves the next stream.
            radio.queue_blocks(2);
            assert_eq!(radio.queued_blocks(), 2);
            assert_eq!(device.rx_blocks().expect("blocks").take(2).count(), 2);
            assert!(!device.is_streaming());
        });
    }

    #[test]
    fn the_documented_scan_retunes_while_the_stream_runs() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            radio.queue_blocks((SETTLE + DWELL) * CHANNELS.len());
            radio.take_requests();
            scan(&mut device, &CHANNELS, SETTLE, DWELL).expect("complete scan");
            assert_eq!(radio.queued_blocks(), 0);

            let log = radio.take_requests();
            let position = |wanted: &dyn Fn(&VendorRequest) -> bool| {
                log.iter().position(wanted).expect("request in the log")
            };
            let receiver_on =
                position(&|r| r.command == Command::ReceiverMode && r.value != RECEIVER_OFF);
            let first_retune = position(&|r| r.command == Command::SetFreq);
            assert!(receiver_on < first_retune, "{log:?}");
            let last = log.last().expect("requests");
            assert_eq!(
                (last.command, last.value),
                (Command::ReceiverMode, RECEIVER_OFF)
            );
            let tuned: Vec<_> = log
                .iter()
                .filter(|r| r.command == Command::SetFreq)
                .map(|r| r.data.clone())
                .collect();
            assert_eq!(
                tuned,
                CHANNELS.map(|freq_hz| freq_hz.to_le_bytes().to_vec())
            );

            let report = device.rx_termination().expect("report");
            assert_eq!(report.reason, RxStopReason::Requested);
            assert_eq!(report.dropped_samples, Some(0));
        });
    }

    #[test]
    fn the_documented_scan_reports_a_stream_that_ends_early() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            // The first channel gets all its blocks. The stream fails
            // behind the block that the second channel discards.
            radio.queue_blocks(SETTLE + DWELL + SETTLE);
            radio.fail_stream(TransferError::Disconnected);
            let error = scan(&mut device, &CHANNELS, SETTLE, DWELL)
                .expect_err("a scan without its blocks")
                .to_string();
            assert!(error.contains("101000000 Hz"), "{error}");
            assert!(error.contains("Disconnected"), "{error}");
        });
    }

    #[test]
    fn a_packed_stream_receives_packed_blocks() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            device.set_sample_type(SampleType::Raw).expect("raw");
            let mut lengths = Vec::new();
            for packed in [false, true] {
                device.set_packing(packed).expect("packing");
                radio.queue_blocks(1);
                let block = device.rx_blocks().expect("blocks").next().expect("block");
                lengths.push(raw_bytes(block).len());
            }
            assert!(lengths[1] > 0 && lengths[1] < lengths[0], "{lengths:?}");
        });
    }

    #[test]
    fn a_panicking_callback_ends_rx_as_the_driver_reports_it() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            radio.queue_blocks(1);
            device
                .start_rx(|_| std::panic::resume_unwind(Box::new("the callback under test fails")))
                .expect("start");
            wait_for_the_end(&device);
            assert!(matches!(device.stop_rx(), Err(Error::StreamingThread)));
            let report = device.rx_termination().expect("report");
            assert_eq!(report.reason, RxStopReason::ConsumerPanicked);
            assert!(report.worker_panicked);
            // The radio still answers.
            device.set_freq(100_000_000).expect("tuned");
        });
    }

    #[test]
    fn a_transfer_error_that_the_driver_retries_does_not_end_the_stream() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            let (blocks, received) = mpsc::channel();
            device
                .start_rx(move |_| blocks.send(()).is_ok())
                .expect("start");
            radio.fail_stream(TransferError::Cancelled);
            radio.queue_blocks(1);
            received
                .recv_timeout(WAIT)
                .expect("the block after the retry");
            device.stop_rx().expect("stop");
            let report = device.rx_termination().expect("report");
            assert_eq!(report.reason, RxStopReason::Requested);
        });
    }

    #[test]
    fn a_run_of_failed_transfers_reaches_the_drivers_retry_limit() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            // More failures in a row than the driver retries.
            for _ in 0..200 {
                radio.fail_stream(TransferError::Cancelled);
            }
            device.start_rx(|_| true).expect("start");
            wait_for_the_end(&device);
            let report = device.rx_termination().expect("report");
            assert_eq!(
                report.reason,
                RxStopReason::RetryLimit(RxRetryCause::Transfer(TransferError::Cancelled))
            );
        });
    }

    #[test]
    fn a_slow_consumer_loses_flooded_blocks_and_the_driver_counts_them() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            let (entered, started) = mpsc::channel();
            let (release, resume) = mpsc::channel::<()>();
            device
                .start_rx(move |_| {
                    // Hold the first block until the test has flooded the queue.
                    if entered.send(()).is_ok() {
                        let _ = resume.recv_timeout(WAIT);
                    }
                    true
                })
                .expect("start");
            radio.queue_blocks(1);
            started.recv_timeout(WAIT).expect("first block");
            radio.flood_blocks(64);
            let flooded = Instant::now();
            while radio.queued_blocks() > 0 {
                assert!(flooded.elapsed() < WAIT, "the reader stopped taking blocks");
                std::thread::yield_now();
            }
            drop(release);
            device.stop_rx().expect("stop");
            let report = device.rx_termination().expect("report");
            assert!(
                report.dropped_samples.is_some_and(|lost| lost > 0),
                "{report:?}"
            );
        });
    }

    #[test]
    fn a_second_stream_on_the_same_radio_is_refused() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut first = radio.open();
            let mut second = radio.open();
            let (blocks, received) = mpsc::channel();
            first
                .start_rx(move |_| blocks.send(()).is_ok())
                .expect("start");

            let error = second.start_rx(|_| true).expect_err("already receiving");
            assert!(matches!(error, Error::Busy), "{error}");
            assert!(!second.is_streaming());
            // The first stream goes on and still gets the script.
            radio.queue_blocks(1);
            received.recv_timeout(WAIT).expect("block");

            first.stop_rx().expect("stop");
            second.start_rx(|_| true).expect("the radio is free again");
            second.stop_rx().expect("stop");
        });
    }

    #[test]
    fn dropping_a_streaming_device_ends_the_stream() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            device.start_rx(|_| true).expect("start");
            radio.take_requests();
            drop(device);
            let off = radio.requests().pop().expect("receiver off");
            assert_eq!(
                (off.command, off.value),
                (Command::ReceiverMode, RECEIVER_OFF)
            );
        });
    }

    #[test]
    fn a_failed_receiver_on_request_is_reported_by_start_rx() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            // Opening the device confirms OFF first, so skip that request.
            device.prepare_rx().expect("idle");
            radio.fail_next(Command::ReceiverMode, TransferError::Disconnected);
            let error = device.start_rx(|_| true).expect_err("unplugged");
            assert_eq!(error.kind(), ErrorKind::Disconnected);
            assert!(!device.is_streaming());
        });
    }

    #[test]
    fn a_radio_unplugged_while_streaming_ends_rx_with_the_drivers_report() {
        bounded(|| {
            let radio = SimulatedRadio::r2();
            let mut device = radio.open();
            let (blocks, received) = mpsc::channel();
            device
                .start_rx(move |_| blocks.send(()).is_ok())
                .expect("start");
            // The fault waits for the callback to return for the block before it.
            radio.queue_blocks(1);
            radio.fail_stream(TransferError::Disconnected);
            assert_eq!(until_the_stream_ends(&received).len(), 1);
            let report = device.rx_termination().expect("report");
            assert_eq!(
                report.reason,
                RxStopReason::Transfer(TransferError::Disconnected)
            );
        });
    }

    #[test]
    fn a_chosen_control_request_fails_with_the_drivers_real_error() {
        let radio = SimulatedRadio::r2();
        let device = radio.open();
        radio.fail_next(Command::SetFreq, TransferError::Stall);
        // Another command does not use up the fault.
        device.set_lna_gain(3).expect("gain");
        let error = device.set_freq(100_000_000).expect_err("stalled");
        assert!(matches!(error, Error::Transfer(TransferError::Stall)));
        assert_eq!(error.kind(), ErrorKind::Rejected);
        // The radio received the request that it failed.
        let failed = radio.requests().pop().expect("request");
        assert_eq!(failed.command, Command::SetFreq);
        // The fault applies to one request.
        device.set_freq(100_000_000).expect("tuned");
    }

    #[test]
    fn vendor_requests_are_recorded_in_order() {
        let radio = SimulatedRadio::r2();
        let mut device = radio.open();
        // Discard what opening the device sent.
        assert_ne!(radio.take_requests().len(), 0);
        assert_eq!(radio.requests().len(), 0);

        device.stop_rx().expect("off");
        device.set_rf_bias(true).expect("bias");
        device.set_freq(100_000_000).expect("tune");

        let requests = radio.requests();
        let commands: Vec<_> = requests.iter().map(|request| request.command).collect();
        assert_eq!(
            commands,
            [Command::ReceiverMode, Command::GpioWrite, Command::SetFreq]
        );
        assert_eq!(requests[0].value, RECEIVER_OFF);
        assert_eq!((requests[1].value, requests[1].index), BIAS_TEE_ON);
        assert!(requests[..2].iter().all(|request| !request.is_read()));
        assert_eq!(requests[2].data, 100_000_000_u32.to_le_bytes());
        assert_eq!(requests[2].length, 4);
        // The log is a snapshot. Reading it does not clear it.
        assert_eq!(radio.requests(), requests);
    }

    #[test]
    fn a_read_request_records_its_length_and_can_be_given_a_reply() {
        let radio = SimulatedRadio::r2();
        let device = radio.open();
        radio.take_requests();
        radio.set_reply(Command::BoardIdRead, [7]);
        assert_eq!(device.board_id().expect("board"), 7);
        let requests = radio.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].command, Command::BoardIdRead);
        assert!(requests[0].is_read());
        assert_eq!(requests[0].length, 1);
        assert_eq!(requests[0].data, [0_u8; 0]);

        // A reply without the status byte is the driver's error to report.
        radio.set_reply(Command::SetLnaGain, []);
        assert!(matches!(
            device.set_lna_gain(3),
            Err(Error::TransferLengthMismatch {
                expected: 1,
                actual: 0
            })
        ));
        // A later reply for the same command replaces the earlier one.
        radio.set_reply(Command::SetLnaGain, [0]);
        device.set_lna_gain(3).expect("gain");
    }

    #[test]
    fn every_handle_of_one_radio_shares_its_script_and_log() {
        let radio = SimulatedRadio::r2();
        let handle = radio.clone();
        let device = radio.open();
        handle.take_requests();
        device.set_vga_gain(5).expect("gain");
        assert_eq!(handle.requests().len(), 1);
        // A dropped device switches the receiver off, as on a real radio.
        drop(device);
        let last = handle.requests().pop().expect("off");
        assert_eq!(
            (last.command, last.value),
            (Command::ReceiverMode, RECEIVER_OFF)
        );
    }
}
