//! Run separately from the model-independent device suite.

use libairspy_rs::commands::SampleType;
use libairspy_rs::{Device, RxStopReason, Samples};

#[path = "support/rx_probe.rs"]
mod probe;
#[path = "support/stall.rs"]
mod stall;
use probe::IQ_HZ;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires one idle Airspy advertising 10 MSPS and a release build"]
    fn hardware_rx() -> Result<(), String> {
        let (mut device, _) = Device::open_verified(None).expect("single verified radio");
        let firmware = device.version_string().expect("firmware");
        tracing::info!(?firmware, "measuring hardware RX");
        device.set_sample_type(SampleType::Int16Iq).expect("IQ");
        assert!(!device.samplerates_inferred());
        assert!(
            device
                .try_samplerates()
                .expect("reported rates")
                .contains(&IQ_HZ)
        );
        device.set_samplerate(IQ_HZ).expect("10 MSPS");
        device.set_freq(100_000_000).expect("100 MHz");
        let (_device, result) = stall::with_stall_guard(device, probe::measure);
        let windows = result?;
        probe::write_report(
            std::io::stdout().lock(),
            "hardware",
            Some(&firmware),
            windows,
        )
        .map_err(|error| format!("write RX report: {error}"))?;
        let [baseline, pressure, recovery] = windows;
        assert!(baseline.sustained(), "baseline lost frames or too slow");
        assert!(pressure.dropped > 0, "pause did not produce a loss report");
        assert!(recovery.sustained(), "recovery lost frames or too slow");
        Ok(())
    }
}
