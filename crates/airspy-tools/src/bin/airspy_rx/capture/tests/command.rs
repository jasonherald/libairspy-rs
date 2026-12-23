//! Exercise the same parsed command through setup, streaming and cleanup.

use clap::Parser;
use libairspy_rs::{Error, PartIdSerial, commands::SampleType};
use std::sync::atomic::Ordering;

use super::{FIXTURE_RATE_HZ, FakeRadio, Script, Step};
use crate::{Args, CaptureStep, Destination, RateDevice, ReceiverSetup, run, run_cli};
use CaptureStep::{BiasOff, Linearity, PrepareRx};
use Step::{
    Data, Flush, Format, Handler, Identity, Off, On, Open, Rate, Ready, Select, Setup, Start, Stop,
    Stream, Tune, Worker,
};

impl RateDevice for FakeRadio<'_> {
    fn set_sample_type(&mut self, format: SampleType) -> Result<(), Error> {
        assert_eq!(format, SampleType::Int16Iq);
        self.script.step(Format).then_some(()).ok_or(Error::Busy)
    }

    fn select_samplerate(&mut self, request: u32) -> Result<u32, Error> {
        assert_eq!(request, 1);
        self.script
            .step(Rate)
            .then_some(FIXTURE_RATE_HZ)
            .ok_or(Error::NotFound)
    }

    fn disable_bias(&mut self) -> Result<(), Error> {
        self.configure(BiasOff).map_err(|()| Error::Other)
    }
}

impl ReceiverSetup for FakeRadio<'_> {
    fn inferred_rates(&self) -> bool {
        false
    }

    fn identity(&self) -> Result<PartIdSerial, Error> {
        self.script
            .step(Identity)
            .then_some(PartIdSerial {
                part_id: [0, 1],
                serial_no: [0, 0, 0, 42],
            })
            .ok_or(Error::NotFound)
    }

    fn configure(&mut self, step: CaptureStep) -> Result<(), ()> {
        self.script.step(Setup(step)).then_some(()).ok_or(())
    }
}

fn command(script: &Script) -> i32 {
    let args = Args::try_parse_from([
        "airspy_rx",
        "-s",
        "0x2a",
        "-a",
        "1",
        "-t",
        "2",
        "-b",
        "1",
        "-g",
        "3",
        "-n",
        "1",
        "-r",
        "-",
    ])
    .expect("parse");
    run_cli(&args, |config| {
        run(
            config,
            |serial| {
                assert_eq!(serial, Some(42));
                if !script.step(Select) {
                    return Err(Error::Busy);
                }
                Ok(FakeRadio::new(script))
            },
            |config| {
                assert_eq!(config.path, "-");
                script
                    .step(Open)
                    .then(|| Destination::stream(script.clone()))
                    .ok_or(())
            },
            || script.step(Handler).then_some(()).ok_or(()),
            &script.interrupted,
        )
    })
}

#[test]
fn selected_receiver_records_one_frame_and_releases_power() {
    let script = Script::default();
    assert_eq!(command(&script), 0);
    assert_eq!(
        script.steps(),
        [
            Select,
            Format,
            Rate,
            Identity,
            Setup(BiasOff),
            Setup(PrepareRx),
            Setup(Linearity(3)),
            Open,
            Handler,
            Tune,
            Start,
            Worker,
            Ready,
            On,
            Stream,
            Data,
            Off,
            Stop,
            Flush,
        ]
    );
    assert_eq!(script.releases.load(Ordering::SeqCst), 1);
}

#[test]
fn setup_failures_do_not_start_rx_or_advance_past_the_failure() {
    for failures in [
        &[Select],
        &[Format],
        &[Rate],
        &[Identity],
        &[Setup(BiasOff)],
        &[Setup(PrepareRx)],
        &[Setup(Linearity(3))],
        &[Open],
    ] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(command(&script), 1, "{failures:?}");
        let steps = script.steps();
        assert_eq!(steps.last(), failures.first());
        assert!(!steps.contains(&Start));
        assert_eq!(steps.contains(&Open), failures == &[Open]);
        assert_eq!(
            script.releases.load(Ordering::SeqCst),
            usize::from(failures != &[Select])
        );
    }
}

#[test]
fn output_failure_and_device_loss_power_down_before_returning_failure() {
    for failures in [&[Stream], &[Data], &[Stop], &[Flush]] {
        let script = Script {
            failures,
            ..Script::default()
        };
        assert_eq!(command(&script), 1, "{failures:?}");
        assert!(script.steps().ends_with(&[Off, Stop, Flush]));
        assert_eq!(script.releases.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn interrupted_command_retries_failed_power_down_even_after_stop() {
    let script = Script {
        interrupt_at: Some(On),
        failures: &[Off, Off],
        ..Script::default()
    };
    assert_eq!(command(&script), 1);
    let steps = script.steps();
    assert!(!steps.contains(&Data));
    assert!(steps.ends_with(&[Off, Off, Stop, Off, Flush]), "{steps:?}");
    assert_eq!(script.releases.load(Ordering::SeqCst), 1);
}
