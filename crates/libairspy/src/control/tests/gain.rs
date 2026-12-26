//! Check gain serialization, failure handling and recovery on the mock transport.

use std::sync::{Arc, Barrier, TryLockError, mpsc};
use std::time::Duration;

use super::{Device, assert_in_setter, mock_device, wire};
use crate::commands::SampleType;
use crate::transport::mock::{BulkRead, ControlCall};
use crate::{Error, Result, TransferError};

const WAIT: Duration = Duration::from_secs(3);

// Two AGC commands and three stage gains in each airspy.c preset.
const GAIN_STEPS: usize = 5;

type Setter = fn(&Device) -> Result<()>;

// Both presets in airspy.c disable mixer and LNA AGC, then set VGA,
// mixer and LNA in that order. Manual gain uses the same sequence.
fn assert_gain_prefix(calls: &[ControlCall], [vga, mixer, lna]: [u16; 3], count: usize) {
    let expected: [(u8, u16); GAIN_STEPS] = [
        (wire::SET_MIXER_AGC, 0),
        (wire::SET_LNA_AGC, 0),
        (wire::SET_VGA_GAIN, vga),
        (wire::SET_MIXER_GAIN, mixer),
        (wire::SET_LNA_GAIN, lna),
    ];
    assert_eq!(calls.len(), count);
    for (call, &(request, index)) in calls.iter().zip(&expected[..count]) {
        assert_in_setter(call, request, index);
    }
}

#[test]
fn manual_and_preset_updates_stop_at_each_failure_and_release_the_lock() {
    // Gain 12 selects index 9 in airspy.c's reversed preset tables.
    let updates: [(Setter, [u16; 3]); 3] = [
        (|d| d.set_manual_gain(9, 6, 10), [10, 6, 9]),
        (|d| d.set_linearity_gain(12), [10, 0, 9]),
        (|d| d.set_sensitivity_gain(12), [5, 8, 13]),
    ];
    for (update, gains) in updates {
        for failed in 0..GAIN_STEPS {
            let (usb, device) = mock_device();
            for failure in [Err(TransferError::Stall), Ok(Vec::new())] {
                let mut replies = vec![Ok(vec![0]); failed];
                replies.push(failure.clone());
                usb.script_reads(replies);
                let error = update(&device).expect_err("failed gain step");
                match failure {
                    Err(cause) => assert!(matches!(error, Error::Transfer(e) if e == cause)),
                    Ok(_) => assert!(matches!(
                        error,
                        Error::TransferLengthMismatch {
                            expected: 1,
                            actual: 0
                        }
                    )),
                }
                assert_gain_prefix(&usb.take_recorded(), gains, failed + 1);
                assert!(device.gain_lock.try_lock().is_ok());

                usb.script_reads(vec![Ok(vec![0]); GAIN_STEPS]);
                device.set_linearity_gain(0).expect("retry after failure");
                assert_gain_prefix(&usb.take_recorded(), [4, 0, 0], GAIN_STEPS);
            }
        }
    }
}

#[test]
fn manual_and_preset_are_serialized() {
    let (usb, device) = mock_device();
    usb.script_reads(vec![Ok(vec![0]); 2 * GAIN_STEPS]);
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        let mut pause = usb.pause_next_control();
        let first = scope.spawn(|| device.set_manual_gain(9, 6, 10));
        // Hold the VGA request in flight. Before serialization a preset
        // here left its VGA value paired with the manual mixer and LNA.
        for _ in 0..2 {
            pause.0.recv_timeout(WAIT).expect("AGC request");
            let next = usb.pause_next_control();
            pause.1.send(()).expect("release AGC request");
            pause = next;
        }
        pause.0.recv_timeout(WAIT).expect("VGA request");
        let second = scope.spawn(|| {
            // Prove the competitor encountered the held lock before
            // releasing the first caller, even on a single-core runner.
            let blocked = matches!(device.gain_lock.try_lock(), Err(TryLockError::WouldBlock));
            start.wait();
            assert!(blocked, "manual update must still own the gain lock");
            device.set_sensitivity_gain(21)
        });
        start.wait();
        pause.1.send(()).expect("release VGA request");
        first.join().expect("manual worker").expect("manual gain");
        second.join().expect("preset worker").expect("preset gain");
    });

    let calls = usb.take_recorded();
    assert_eq!(calls.len(), 2 * GAIN_STEPS);
    let (manual, preset) = calls.split_at(GAIN_STEPS);
    assert_gain_prefix(manual, [10, 6, 9], GAIN_STEPS);
    assert_gain_prefix(preset, [13, 12, 14], GAIN_STEPS);
}

#[test]
fn every_gain_and_agc_setter_holds_the_same_lock_through_each_response() {
    let setters: [(usize, Setter); 8] = [
        (1, |d| d.set_lna_gain(3)),
        (1, |d| d.set_mixer_gain(4)),
        (1, |d| d.set_vga_gain(5)),
        (1, |d| d.set_lna_agc(true)),
        (1, |d| d.set_mixer_agc(true)),
        (GAIN_STEPS, |d| d.set_manual_gain(9, 6, 10)),
        (GAIN_STEPS, |d| d.set_sensitivity_gain(17)),
        (GAIN_STEPS, |d| d.set_linearity_gain(0)),
    ];
    for (steps, update) in setters {
        let (usb, device) = mock_device();
        usb.script_reads(vec![Ok(vec![0]); steps]);
        std::thread::scope(|scope| {
            let mut pause = usb.pause_next_control();
            let worker = scope.spawn(|| update(&device));
            for step in 1..=steps {
                pause.0.recv_timeout(WAIT).expect("gain request");
                // Check exclusion directly, independent of thread scheduling.
                assert!(matches!(
                    device.gain_lock.try_lock(),
                    Err(TryLockError::WouldBlock)
                ));
                if step == steps {
                    pause.1.send(()).expect("release last request");
                    break;
                }
                let next = usb.pause_next_control();
                pause.1.send(()).expect("release request");
                pause = next;
            }
            worker.join().expect("worker").expect("gain update");
        });
        assert!(device.gain_lock.try_lock().is_ok());
    }
}

#[test]
fn paused_gain_allows_other_radios_and_rx_callback_controls_to_progress() {
    let (usb, mut device) = mock_device();
    let (other_usb, other) = mock_device();
    other_usb.script_reads(vec![Ok(vec![0])]);
    usb.script_bulk(vec![BulkRead::Fill(0), BulkRead::WaitForStop]);
    device
        .set_sample_type(SampleType::Raw)
        .expect("sample type");
    let (send, receive) = mpsc::channel::<Arc<Device>>();
    let (result, callback) = mpsc::channel();
    device
        .start_rx(move |_| {
            let radio = receive.recv_timeout(WAIT).expect("gain in progress");
            let tuned = radio.set_freq(100_000_000);
            drop(radio);
            result.send(tuned).expect("report callback result");
            true
        })
        .expect("start");

    let device = Arc::new(device);
    usb.script_reads(vec![Ok(vec![0]); GAIN_STEPS]);
    std::thread::scope(|scope| {
        let (entered, resume) = usb.pause_next_control();
        let worker = scope.spawn(|| device.set_linearity_gain(14));
        entered.recv_timeout(WAIT).expect("gain request");
        other.set_lna_gain(5).expect("independent device");
        send.send(Arc::clone(&device)).expect("release callback");
        callback
            .recv_timeout(WAIT)
            .expect("callback progressed")
            .expect("tune");
        resume.send(()).expect("release gain request");
        worker.join().expect("worker").expect("gain update");
    });
    let mut device = Arc::try_unwrap(device).expect("callback released handle");
    device.stop_rx().expect("stop");
}

#[test]
fn a_poisoned_gain_lock_rejects_updates_before_usb_access() {
    let (usb, device) = mock_device();
    let lock = &device.gain_lock;
    let result = std::panic::catch_unwind(|| {
        let _guard = lock.lock().expect("initial lock");
        std::panic::resume_unwind(Box::new("interrupted gain update"));
    });
    assert!(result.is_err());
    assert!(matches!(device.set_lna_agc(true), Err(Error::Thread)));
    assert!(matches!(
        device.set_manual_gain(9, 6, 10),
        Err(Error::Thread)
    ));
    assert_eq!(usb.take_recorded(), []);
}
