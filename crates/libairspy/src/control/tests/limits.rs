//! Check the exported receiver limits against the C sources and the setters.

use super::{Device, assert_in_setter, mock_device, wire};
use crate::Result;
use crate::device::{
    AIRSPY_RX_FREQ_RANGE_HZ, DOCUMENTED_FREQ_RANGE_HZ, LINEARITY_GAIN_MAX, LNA_GAIN_MAX,
    MIXER_GAIN_MAX, SENSITIVITY_GAIN_MAX, VGA_GAIN_MAX,
};

type Setter = fn(&Device, u8) -> Result<()>;

#[test]
fn limits_match_the_c_sources() {
    // airspy.h: "freq_hz shall be between 24000000(24MHz) and
    // 1750000000(1.75GHz)".
    assert_eq!(DOCUMENTED_FREQ_RANGE_HZ, 24_000_000..=1_750_000_000);
    // airspy_rx.c rejects `freq_hz >= FREQ_HZ_MAX || freq_hz < FREQ_HZ_MIN`
    // with FREQ_HZ_MIN 24000000 and FREQ_HZ_MAX 1900000000.
    assert_eq!(AIRSPY_RX_FREQ_RANGE_HZ, 24_000_000..1_900_000_000);
    // airspy.c clamps `value > 14` (LNA) and `value > 15` (mixer, VGA).
    assert_eq!((LNA_GAIN_MAX, MIXER_GAIN_MAX, VGA_GAIN_MAX), (14, 15, 15));
    // GAIN_COUNT (22) entries in each preset table of airspy.c.
    assert_eq!((LINEARITY_GAIN_MAX, SENSITIVITY_GAIN_MAX), (21, 21));
}

#[test]
fn the_tool_range_extends_the_documented_one_upward_only() {
    assert_eq!(
        AIRSPY_RX_FREQ_RANGE_HZ.start,
        *DOCUMENTED_FREQ_RANGE_HZ.start()
    );
    assert!(AIRSPY_RX_FREQ_RANGE_HZ.contains(DOCUMENTED_FREQ_RANGE_HZ.end()));
}

#[test]
fn a_stage_maximum_is_sent_unchanged_and_larger_values_clamp_to_it() {
    let stages: [(Setter, u8, u8); 3] = [
        (|d, v| d.set_lna_gain(v), wire::SET_LNA_GAIN, LNA_GAIN_MAX),
        (
            |d, v| d.set_mixer_gain(v),
            wire::SET_MIXER_GAIN,
            MIXER_GAIN_MAX,
        ),
        (|d, v| d.set_vga_gain(v), wire::SET_VGA_GAIN, VGA_GAIN_MAX),
    ];
    for (set, request, max) in stages {
        let (usb, device) = mock_device();
        // The step below the maximum must stay distinct from it.
        for (value, sent) in [(max - 1, max - 1), (max, max), (max + 1, max)] {
            usb.script_reads(vec![Ok(vec![0])]);
            set(&device, value).expect("gain");
            let calls = usb.take_recorded();
            assert_eq!(calls.len(), 1);
            assert_in_setter(&calls[0], request, u16::from(sent));
        }
    }
}

#[test]
fn a_preset_maximum_selects_the_first_table_entry_and_larger_values_clamp_to_it() {
    // [vga, mixer, lna] of the first two entries in airspy.c's
    // airspy_linearity_*_gains and airspy_sensitivity_*_gains tables.
    let presets: [(Setter, u8, [[u16; 3]; 2]); 2] = [
        (
            |d, v| d.set_linearity_gain(v),
            LINEARITY_GAIN_MAX,
            [[13, 12, 14], [12, 12, 14]],
        ),
        (
            |d, v| d.set_sensitivity_gain(v),
            SENSITIVITY_GAIN_MAX,
            [[13, 12, 14], [12, 12, 14]],
        ),
    ];
    for (set, max, [first, second]) in presets {
        let (usb, device) = mock_device();
        for (value, [vga, mixer, lna]) in [(max - 1, second), (max, first), (max + 1, first)] {
            usb.script_reads(vec![Ok(vec![0]); 5]);
            set(&device, value).expect("preset");
            let calls = usb.take_recorded();
            assert_eq!(calls.len(), 5);
            assert_in_setter(&calls[2], wire::SET_VGA_GAIN, vga);
            assert_in_setter(&calls[3], wire::SET_MIXER_GAIN, mixer);
            assert_in_setter(&calls[4], wire::SET_LNA_GAIN, lna);
        }
    }
}
