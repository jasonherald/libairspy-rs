//! Exercise the capture callback and final diagnostics without a USB device.

use std::io::{self, Read};
use std::sync::Mutex;
use std::time::Instant;

use super::super::prepare_output;
use super::{
    FIXTURE_RATE_HZ, FakeRadio, SETTLED_IQ, Script, Step, capture_config, finalize, record,
};
use crate::{
    Destination, SampleType, StopReason, Transfer, on_transfer, open_output_with_stdout,
    report_capture,
};
use libairspy_rs::Samples;

// The packed RAW group in airspy.c carries eight samples in twelve bytes.
// Each fixture delivers two groups (16 frames), including for converted data.
fn samples(kind: SampleType, packed: bool) -> Samples<'static> {
    match kind {
        SampleType::Float32Iq => Samples::Float32(&[0.0; 32]),
        SampleType::Float32Real => Samples::Float32(&[0.0; 16]),
        SampleType::Int16Iq => Samples::Int16(&[0; 32]),
        SampleType::Int16Real => Samples::Int16(&[0; 16]),
        SampleType::Uint16Real => Samples::Uint16(&[0; 16]),
        SampleType::Raw if packed => Samples::Raw(&[0; 24]),
        SampleType::Raw => Samples::Raw(&[0; 32]),
    }
}

fn check_counts(kind: &str, packing: &str, expected_bytes: usize) {
    // Two full blocks and half the last one. Every preceding gap counts.
    let config = capture_config(&["-t", kind, "-p", packing, "-n", "40"]);
    let (mut reader, writer) = io::pipe().expect("stdout pipe");
    let output =
        open_output_with_stdout(&config, || Ok(Destination::stream(writer))).expect("stdout");
    let mut state = prepare_output(&config, output, FIXTURE_RATE_HZ).expect("setup");
    state.settling_frames = 1;
    let shared = Mutex::new(state);
    let started = Instant::now();
    let deliver = |dropped_samples| {
        let sample_type = config.stream_sample_type();
        let transfer = Transfer {
            sample_type,
            samples: samples(sample_type, config.packing),
            dropped_samples,
        };
        on_transfer(
            &shared,
            started.elapsed(),
            sample_type,
            config.packing,
            &transfer,
        )
    };
    assert!(deliver(999)); // Settling never contributes to the loss total.
    assert!(deliver(32));
    assert!(deliver(0));
    assert!(!deliver(16));
    {
        let state = crate::lock_shared(&shared);
        assert_eq!(state.remaining, Some(0));
        assert_eq!(state.dropped_frames, 48);
    }
    assert!(finalize(&config, &shared, FIXTURE_RATE_HZ));
    assert_eq!(
        report_capture(
            &config,
            &shared,
            started.elapsed(),
            StopReason::SampleLimit,
            true
        ),
        1
    );
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).expect("stdout");
    assert_eq!(bytes, vec![0; expected_bytes], "-t {kind} -p {packing}");
}

#[test]
fn all_formats_count_reports_once_and_keep_binary_stdout_clean() {
    for packing in ["0", "1"] {
        for (kind, bytes) in [("0", 320), ("1", 160), ("2", 160), ("3", 80), ("4", 80)] {
            check_counts(kind, packing, bytes);
        }
    }
    check_counts("5", "0", 80);
    check_counts("5", "1", 60);
}

#[test]
fn lossy_wav_finishes_the_budget_and_finalizes_after_power_cleanup() {
    let directory = tempfile::tempdir().expect("WAV directory");
    let mut config = capture_config(&["-w", "-b", "1", "-n", "3"]);
    let path = directory.path().join(&config.path);
    config.path = path.to_str().expect("path").to_owned();
    let script = Script::default();
    let mut radio = FakeRadio::new(&script);
    radio.settled_drops = &[2, 0, 4];
    let status = record(
        radio,
        &config,
        FIXTURE_RATE_HZ,
        crate::open_output,
        || Ok(()),
        &script.interrupted,
    );
    assert_eq!(status, 1);
    assert!(
        script
            .steps()
            .ends_with(&[Step::On, Step::Stream, Step::Off, Step::Stop])
    );
    let bytes = std::fs::read(path).expect("final WAV");
    let (header, payload) = bytes.split_at(super::WAV_HEADER_LEN);
    assert_eq!(
        payload,
        SETTLED_IQ.map(i16::to_le_bytes).as_flattened().repeat(3)
    );
    assert_eq!(
        header,
        crate::wav_header_finalized(bytes.len() as u64, &config.wav_params, FIXTURE_RATE_HZ)
            .expect("WAV header")
    );
}

fn record_iq(options: &[&str], drops: &'static [u64], script: &Script) -> i32 {
    let mut radio = FakeRadio::new(script);
    radio.settled_drops = drops;
    record(
        radio,
        &capture_config(options),
        FIXTURE_RATE_HZ,
        |_| Ok(crate::Destination::stream(script.clone())),
        || Ok(()),
        &script.interrupted,
    )
}

// Linux runs these same cases in a child to check both diagnostic streams.
#[cfg_attr(not(target_os = "linux"), test)]
fn run_summary_cases() {
    // No loss during recording, despite setup, bias drain and settling reports.
    assert_eq!(
        record_iq(&["-n", "1", "-b", "1"], &[0], &Script::default()),
        0
    );
    assert_eq!(record_iq(&["-n", "0"], &[5], &Script::default()), 0);
    check_counts("3", "0", 80);
    check_counts("5", "1", 60);
    // A full-width sum must not wrap back to zero and hide a gap.
    assert_eq!(
        record_iq(&["-n", "2", "-b", "1"], &[u64::MAX, 1], &Script::default()),
        1
    );
    for (drops, status) in [(&[0, 0], 0), (&[2, 3], 1)] {
        let cancel = Script {
            interrupt_at: Some(Step::Data),
            ..Script::default()
        };
        assert_eq!(record_iq(&[], drops, &cancel), status);
    }
    let failure = Script {
        failures: &[Step::Data, Step::Stop],
        ..Script::default()
    };
    assert_eq!(record_iq(&["-n", "1"], &[7], &failure), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn summaries_and_progress_report_loss_on_stderr() {
    // Isolate the process-wide diagnostics from other concurrent tests.
    const CHILD: &str = "AIRSPY_RX_LOSS_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        run_summary_cases();
        return;
    }
    // Run the current binary even if its original path has been replaced.
    let output = std::process::Command::new("/proc/self/exe")
        .args([
            "--exact",
            "capture::tests::loss::summaries_and_progress_report_loss_on_stderr",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("run summary cases");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    check_diagnostics(&log);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for text in ["Dropped frames", "Warning:", "Streaming at"] {
        assert!(!stdout.contains(text), "{stdout}");
    }
}

#[cfg(target_os = "linux")]
fn check_diagnostics(log: &str) {
    let summaries: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("Dropped frames"))
        .collect();
    assert_eq!(
        summaries,
        [
            "Dropped frames (I/Q pairs): 0",
            "Dropped frames (I/Q pairs): 0",
            "Dropped frames (ADC samples): 48",
            "Dropped frames (ADC samples): 48",
            "Dropped frames (I/Q pairs): 18446744073709551616",
            "Dropped frames (I/Q pairs): 0",
            "Dropped frames (I/Q pairs): 5",
            "Dropped frames (I/Q pairs): 7",
        ],
        "{log}"
    );
    assert_eq!(
        log.matches("Warning: the driver dropped samples").count(),
        5
    );
    let progress = log
        .lines()
        .filter(|line| line.starts_with("Streaming at"))
        .collect::<Vec<_>>();
    assert_eq!(
        progress,
        [
            "Streaming at 6.000 MSPS",
            "Streaming at 6.000 MSPS, dropped 5 I/Q pairs"
        ]
    );
    assert!(log.contains("Failed to write file"), "{log}");
    assert!(log.contains("airspy_stop_rx() failed"), "{log}");
}
