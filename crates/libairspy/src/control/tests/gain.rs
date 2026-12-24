//! Pause a mock control transfer without locking the USB log.

use std::sync::{Arc, Barrier, TryLockError, mpsc};
use std::time::Duration;

use super::{Device, assert_in_setter, mock_device, wire};
use crate::commands::SampleType;
use crate::transport::mock::BulkRead;
use crate::{Error, Result};

const WAIT: Duration = Duration::from_secs(3);

#[test]
fn manual_and_preset_are_serialized() {
    let (usb, device) = mock_device();
    usb.script_reads(vec![Ok(vec![0]); 10]);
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
    assert_eq!(calls.len(), 10);
    let (updates, _) = calls.as_chunks::<5>();
    for (sequence, (lna, mixer, vga)) in updates.iter().zip([(9, 6, 10), (14, 12, 13)]) {
        assert_in_setter(&sequence[0], wire::SET_MIXER_AGC, 0);
        assert_in_setter(&sequence[1], wire::SET_LNA_AGC, 0);
        assert_in_setter(&sequence[2], wire::SET_VGA_GAIN, vga);
        assert_in_setter(&sequence[3], wire::SET_MIXER_GAIN, mixer);
        assert_in_setter(&sequence[4], wire::SET_LNA_GAIN, lna);
    }
}

#[test]
fn every_gain_and_agc_setter_holds_the_same_lock_through_each_response() {
    type Setter = fn(&Device) -> Result<()>;
    let setters: [(usize, Setter); 8] = [
        (1, |d| d.set_lna_gain(3)),
        (1, |d| d.set_mixer_gain(4)),
        (1, |d| d.set_vga_gain(5)),
        (1, |d| d.set_lna_agc(true)),
        (1, |d| d.set_mixer_agc(true)),
        (5, |d| d.set_manual_gain(9, 6, 10)),
        (5, |d| d.set_sensitivity_gain(17)),
        (5, |d| d.set_linearity_gain(0)),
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
    usb.script_reads(vec![Ok(vec![0]); 5]);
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
