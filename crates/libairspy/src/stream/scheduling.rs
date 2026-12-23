//! Exercise the production RX workers with a timed mock endpoint.

use super::{BUFFER_SIZE, Device, RxStopReason, SampleType, Samples};
use crate::transport::mock::{BulkRead, MockTransport};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "../../tests/support/rx_probe.rs"]
mod probe;
use probe::{FRAMES, IQ_HZ, PAUSE, PRESSURE, Probe, STEADY, TOTAL, Window};

#[test]
#[ignore = "timed simulation for release builds, no hardware"]
fn paced_rx() {
    assert_eq!(FRAMES as usize * 4, BUFFER_SIZE);
    let transport = Arc::new(MockTransport::default());
    let mut device = transport.open_device();
    device.set_sample_type(SampleType::Int16Iq).expect("IQ");
    let period = Duration::from_secs_f64(f64::from(FRAMES) / f64::from(IQ_HZ));
    // Leave room for dropped blocks. Fail explicitly on script exhaustion.
    let reads = (0..TOTAL * 2)
        .map(|i| BulkRead::Paced(period * i))
        .chain([BulkRead::Fail(crate::TransferError::Disconnected)])
        .collect();
    transport.script_bulk(reads);
    // Report timings without imposing a performance threshold on shared CI.
    let [baseline, pressure, recovery] = probe::measure(&mut device, "mock").expect("paced RX");
    assert!(pressure.dropped > 0, "pause did not produce a loss report");
    println!(
        "RX mock baseline_ok={} recovery_ok={}",
        baseline.sustained(),
        recovery.sustained()
    );
}

#[test]
fn disconnect_cannot_produce_a_partial_measurement() {
    let transport = Arc::new(MockTransport::default());
    let mut device = transport.open_device();
    device.set_sample_type(SampleType::Int16Iq).expect("IQ");
    transport.script_bulk(vec![
        BulkRead::Paced(Duration::ZERO),
        BulkRead::FailAfterDelivery(crate::TransferError::Disconnected),
    ]);
    let error = probe::measure(&mut device, "mock").expect_err("disconnected");
    assert!(error.contains("Disconnected"), "{error}");
    assert!(!device.is_streaming());
}

#[test]
fn boundaries_assign_each_interval_and_loss_report_once() {
    let mut probe = Probe::default();
    let start = Instant::now();
    let tick = Duration::from_millis(6);
    for block in 0..=TOTAL {
        let delay = if block > STEADY {
            PAUSE
        } else {
            Duration::ZERO
        };
        let drops = match block {
            0 => 1,
            STEADY => 2,
            n if n == STEADY + 1 => 4,
            n if n == STEADY + PRESSURE => 8,
            n if n == STEADY + PRESSURE + 1 => 16,
            TOTAL => 32,
            _ => 0,
        };
        probe.record(start + tick * block + delay, drops);
    }
    let [baseline, pressure, recovery] = probe.windows;
    assert_eq!(probe.blocks, TOTAL);
    assert_eq!(baseline.elapsed, tick * STEADY);
    assert_eq!(pressure.elapsed, tick * PRESSURE + PAUSE);
    assert_eq!(recovery.elapsed, tick * STEADY);
    assert_eq!(baseline.frames, STEADY * FRAMES);
    assert_eq!(pressure.frames, PRESSURE * FRAMES);
    assert_eq!(recovery.frames, STEADY * FRAMES);
    assert_eq!(
        [baseline.dropped, pressure.dropped, recovery.dropped],
        [3, 12, 48]
    );
}

#[test]
fn sustained_requires_time_no_losses_and_more_than_ninety_percent() {
    let mut window = Window {
        frames: 9_000_000,
        elapsed: Duration::from_secs(1),
        dropped: 0,
    };
    assert!(!window.sustained());
    window.frames += 1;
    assert!(window.sustained());
    window.dropped = 1;
    assert!(!window.sustained());
    window.dropped = 0;
    window.elapsed = Duration::ZERO;
    assert!(!window.sustained());
}
