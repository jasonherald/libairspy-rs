//! Opt-in end-to-end settling check. Requires one idle R2 and stable,
//! distinguishable power levels at 100 and 900 MHz. Bias stays off.

#[cfg(test)]
mod tests {
    use std::process::Command;

    // Three unpacked or four packed transfers of interleaved i16 IQ.
    const FRAMES: usize = 196_608;
    const FRAME_BYTES: usize = 2 * size_of::<i16>();
    // Compare equal 2,048-frame windows. The first is short enough to
    // reveal the transient that averaging the whole first block hides.
    const WINDOW_BYTES: usize = 2_048 * FRAME_BYTES;
    const MAX_DRIFT_DB: f64 = 6.0;
    const MIN_CONTRAST_DB: f64 = 2.0 * MAX_DRIFT_DB;

    fn power_db(window: &[u8]) -> f64 {
        let energy: f64 = window
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| f64::from(i16::from_le_bytes(pair)).powi(2))
            .sum();
        assert!(energy > 0.0, "no IQ energy");
        10.0 * energy.log10()
    }

    fn capture(serial: &str, index: &str, packing: &str, mhz: &str) -> f64 {
        let output = Command::new(env!("CARGO_BIN_EXE_airspy_rx"))
            .args([
                "-s",
                serial,
                "-r",
                "-",
                "-b",
                "0",
                "-t",
                "2",
                "-g",
                "14",
                "-a",
                index,
                "-p",
                packing,
                "-f",
                mhz,
                "-n",
                &FRAMES.to_string(),
            ])
            .output()
            .expect("run airspy_rx");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = output.stdout;
        assert_eq!(bytes.len(), FRAMES * FRAME_BYTES);
        let first = power_db(&bytes[..WINDOW_BYTES]);
        let last = power_db(&bytes[bytes.len() - WINDOW_BYTES..]);
        let drift = (first - last).abs();
        eprintln!(
            "rate index {index}, packing {packing}, {mhz} MHz, first/last difference {drift:.2} dB"
        );
        assert!(
            drift < MAX_DRIFT_DB,
            "first samples differ from settled power"
        );
        last
    }

    #[test]
    #[ignore = "requires one idle R2 with stable RF power at 100 and 900 MHz at least 12 dB apart"]
    fn first_recorded_samples_follow_alternating_tunes() {
        let devices = libairspy_rs::list_devices().expect("list devices");
        assert_eq!(devices.len(), 1, "connect only the intended receiver");
        let serial = devices[0].to_string();
        // End at the default R2 rate with packing off.
        for index in ["1", "0"] {
            for packing in ["1", "0"] {
                let [before, other, after] =
                    ["100", "900", "100"].map(|mhz| capture(&serial, index, packing, mhz));
                let contrast = (before - other).abs().min((after - other).abs());
                eprintln!("band contrast {contrast:.2} dB");
                assert!(
                    contrast >= MIN_CONTRAST_DB,
                    "insufficient contrast to identify the requested band"
                );
                assert!(
                    (before - after).abs() < MAX_DRIFT_DB,
                    "reference band changed"
                );
            }
        }
    }
}
