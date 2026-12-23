//! Hardware discovery checks shared with the offline rate-table fixtures.

use libairspy_rs::device::MAX_SAMPLERATE_INDEX;

// The two NOS builds tested on the R2 share this indexed IQ table.
// https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/airspy_nos_conf.c#L159-L205
const R2_IQ: [u32; 2] = [10_000_000, 2_500_000];

fn reference_nos_build(firmware: &str) -> bool {
    let Some(release) = firmware.strip_prefix("AirSpy NOS ") else {
        return false;
    };
    // Match the build token before the date. Other builds may change the table.
    matches!(
        release.split_ascii_whitespace().next(),
        Some("v1.0.0-rc10" | "v1.0.0-rc10-0-g946184a" | "v1.0.0-rc10-6" | "v1.0.0-rc10-6-g4008185")
    )
}

pub(super) fn validate(
    firmware: &str,
    inferred: bool,
    iq: &[u32],
    real: &[u32],
) -> Result<(), String> {
    // The legacy rc3 fallback looks exactly like a reported R2 table.
    if inferred {
        return Err(format!(
            "{firmware} uses inferred rates, cannot verify firmware discovery"
        ));
    }
    if iq.is_empty() || iq.len() > usize::from(MAX_SAMPLERATE_INDEX) + 1 {
        return Err(format!("invalid IQ rate count {}", iq.len()));
    }
    if real.len() != iq.len() {
        return Err(format!(
            "rate count changed from {} to {} in real mode",
            iq.len(),
            real.len()
        ));
    }
    for (index, (&hz, &real_hz)) in iq.iter().zip(real).enumerate() {
        if hz == 0 || hz.checked_mul(2) != Some(real_hz) {
            return Err(format!(
                "invalid rates at index {index}: IQ {hz} Hz, real {real_hz} Hz"
            ));
        }
    }
    if reference_nos_build(firmware) && iq != R2_IQ {
        return Err(format!(
            "{firmware} reported IQ rates {iq:?}, expected {R2_IQ:?}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOS: &str = "AirSpy NOS v1.0.0-rc10-6-g4008185";
    const MINI: &str = "AirSpy MINI v1.0.0-rc10-6-g4008185";

    #[test]
    fn reference_r2_firmware_keeps_both_rates_in_index_order() {
        for firmware in [
            "AirSpy NOS v1.0.0-rc10",
            "AirSpy NOS v1.0.0-rc10-0-g946184a 2016-09-19",
            "AirSpy NOS v1.0.0-rc10-6",
            NOS,
        ] {
            validate(
                firmware,
                false,
                &[10_000_000, 2_500_000],
                &[20_000_000, 5_000_000],
            )
            .expect("R2");
            let error = validate(
                firmware,
                false,
                &[2_500_000, 10_000_000],
                &[5_000_000, 20_000_000],
            )
            .expect_err("reordered R2 table");
            assert!(error.contains("expected"), "{error}");
            assert!(validate(firmware, false, &[10_000_000], &[20_000_000]).is_err());
        }
    }

    #[test]
    fn mini_and_other_builds_do_not_inherit_the_r2_table() {
        validate(
            MINI,
            false,
            &[6_000_000, 3_000_000],
            &[12_000_000, 6_000_000],
        )
        .expect("Mini");
        // Synthetic advertised table. A shared 10 MSPS rate cannot identify a model.
        validate(
            "AirSpy MINI custom",
            false,
            &[10_000_000, 6_000_000, 3_000_000],
            &[20_000_000, 12_000_000, 6_000_000],
        )
        .expect("10 MSPS Mini");
        validate(
            "AirSpy NOS v1.0.0-rc10-60",
            false,
            &[4_096_000],
            &[8_192_000],
        )
        .expect("other build");
    }

    #[test]
    fn inferred_rates_cannot_stand_in_for_a_discovery_reply() {
        for firmware in ["AirSpy NOS v1.0.0-rc3", NOS, MINI] {
            let error = validate(firmware, true, &R2_IQ, &[20_000_000, 5_000_000])
                .expect_err("inferred table");
            assert!(error.contains("inferred"), "{error}");
        }
    }

    #[test]
    fn generic_validation_checks_every_rate_and_its_matching_real_index() {
        for (iq, real) in [
            (&[][..], &[][..]),
            (&[1; 65], &[2; 65]),
            (&[1, 0], &[2, 0]),
            (&[1, 1 << 31], &[2, 0]),
            (&[1, 2], &[2]),
            (&[1], &[2, 4]),
            (&[1, 2], &[4, 2]),
            (&[1, 2], &[2, 5]),
        ] {
            assert!(validate(MINI, false, iq, real).is_err(), "{iq:?}, {real:?}");
        }
        validate(MINI, false, &[u32::MAX / 2; 64], &[u32::MAX - 1; 64]).expect("valid limits");
    }
}
