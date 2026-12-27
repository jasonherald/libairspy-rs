//! Device control-surface setters, ported from `airspy.c`.

use crate::commands::{Command, GpioPin, GpioPort};
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transfer::{NO_WINDEX, NO_WVALUE};
use crate::transport::UsbTransport;

/// IN setters put the value in wIndex and require a one-byte status.
pub(crate) fn in_setter(handle: &dyn UsbTransport, command: Command, index: u16) -> Result<()> {
    let mut status = [0u8; 1];
    let n = crate::transfer::vendor_in(handle, command, NO_WVALUE, index, &mut status)?;
    if n < status.len() {
        return Err(Error::TransferLengthMismatch {
            expected: status.len(),
            actual: n,
        });
    }
    Ok(())
}

/// `GAIN_COUNT` (airspy.c) — entries in each composite-gain table.
const GAIN_COUNT: usize = 22;

// The composite-gain tables from airspy.c (BSD-3-Clause), transcribed
// verbatim: airspy_linearity_*_gains / airspy_sensitivity_*_gains.
#[rustfmt::skip]
const LINEARITY_VGA_GAINS: [u8; GAIN_COUNT] =
    [13, 12, 11, 11, 11, 11, 11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 9, 8, 7, 6, 5, 4];
#[rustfmt::skip]
const LINEARITY_MIXER_GAINS: [u8; GAIN_COUNT] =
    [12, 12, 11, 9, 8, 7, 6, 6, 5, 0, 0, 1, 0, 0, 2, 2, 1, 1, 1, 1, 0, 0];
#[rustfmt::skip]
const LINEARITY_LNA_GAINS: [u8; GAIN_COUNT] =
    [14, 14, 14, 13, 12, 10, 9, 9, 8, 9, 8, 6, 5, 3, 1, 0, 0, 0, 0, 0, 0, 0];
#[rustfmt::skip]
const SENSITIVITY_VGA_GAINS: [u8; GAIN_COUNT] =
    [13, 12, 11, 10, 9, 8, 7, 6, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4];
#[rustfmt::skip]
const SENSITIVITY_MIXER_GAINS: [u8; GAIN_COUNT] =
    [12, 12, 12, 12, 11, 10, 10, 9, 9, 8, 7, 4, 4, 4, 3, 2, 2, 1, 0, 0, 0, 0];
#[rustfmt::skip]
const SENSITIVITY_LNA_GAINS: [u8; GAIN_COUNT] =
    [14, 14, 14, 14, 14, 14, 14, 14, 14, 13, 12, 12, 9, 9, 8, 7, 6, 5, 3, 2, 1, 0];

/// The tuning range that `airspy.h` documents for `airspy_set_freq`:
/// 24 MHz to 1.75 GHz, both included.
///
/// [`Device::set_freq`] does not check this range. Use it to refuse a
/// request before it reaches the radio. [`AIRSPY_RX_FREQ_RANGE_HZ`] is
/// the wider range that the reference tool accepts.
///
/// ```
/// use libairspy_rs::device::{AIRSPY_RX_FREQ_RANGE_HZ, DOCUMENTED_FREQ_RANGE_HZ};
///
/// assert!(DOCUMENTED_FREQ_RANGE_HZ.contains(&97_500_000));
/// // The tool also accepts 1.8 GHz, above the documented range.
/// assert!(!DOCUMENTED_FREQ_RANGE_HZ.contains(&1_800_000_000));
/// assert!(AIRSPY_RX_FREQ_RANGE_HZ.contains(&1_800_000_000));
/// // Neither range reaches down to 8 MHz.
/// assert!(!AIRSPY_RX_FREQ_RANGE_HZ.contains(&8_000_000));
/// ```
pub const DOCUMENTED_FREQ_RANGE_HZ: core::ops::RangeInclusive<u32> = 24_000_000..=1_750_000_000;

/// The tuning range that the reference `airspy_rx` tool accepts: 24 MHz
/// up to, but not including, 1.9 GHz (`FREQ_HZ_MIN` and `FREQ_HZ_MAX` in
/// `airspy_rx.c`).
///
/// The tool's own comment calls the upper limit "1900MHz (officially
/// 1750MHz)". The part above [`DOCUMENTED_FREQ_RANGE_HZ`] is accepted by
/// the tool but not documented for the receiver.
pub const AIRSPY_RX_FREQ_RANGE_HZ: core::ops::Range<u32> = 24_000_000..1_900_000_000;

/// The highest LNA gain. `airspy_set_lna_gain` in `airspy.c` clamps
/// larger values to it, and so does [`Device::set_lna_gain`].
pub const LNA_GAIN_MAX: u8 = 14;
/// The highest mixer gain. `airspy_set_mixer_gain` in `airspy.c` clamps
/// larger values to it, and so does [`Device::set_mixer_gain`].
pub const MIXER_GAIN_MAX: u8 = 15;
/// The highest VGA gain. `airspy_set_vga_gain` in `airspy.c` clamps
/// larger values to it, and so does [`Device::set_vga_gain`].
pub const VGA_GAIN_MAX: u8 = 15;
/// The highest linearity preset, the last of the `GAIN_COUNT` (22)
/// steps in `airspy.c`. [`Device::set_linearity_gain`] clamps larger
/// values to it.
pub const LINEARITY_GAIN_MAX: u8 = PRESET_GAIN_MAX;
/// The highest sensitivity preset, the last of the `GAIN_COUNT` (22)
/// steps in `airspy.c`. [`Device::set_sensitivity_gain`] clamps larger
/// values to it.
pub const SENSITIVITY_GAIN_MAX: u8 = PRESET_GAIN_MAX;

/// Both presets index tables of `GAIN_COUNT` entries.
const PRESET_GAIN_MAX: u8 = 21;
const _: () = assert!(PRESET_GAIN_MAX as usize == GAIN_COUNT - 1);

/// One step of a gain update. Single setters and presets share the
/// same encoding and clamping rules without recursively locking.
enum GainSetting {
    Lna(u8),
    Mixer(u8),
    Vga(u8),
    LnaAgc(bool),
    MixerAgc(bool),
}

impl Device {
    /// Tune the receiver (`airspy_set_freq`): the target frequency in
    /// Hz travels as a 4-byte little-endian payload (`set_freq_params_t`
    /// with `TO_LE`, airspy.c).
    ///
    /// The C header documents 24 MHz – 1.75 GHz as the valid range but
    /// the library does not enforce it, and neither does this port —
    /// the firmware is the authority. To refuse a request before it
    /// reaches the radio, check it against [`DOCUMENTED_FREQ_RANGE_HZ`]
    /// or the wider [`AIRSPY_RX_FREQ_RANGE_HZ`].
    pub fn set_freq(&self, freq_hz: u32) -> Result<()> {
        self.out_setter(
            Command::SetFreq,
            NO_WVALUE,
            NO_WINDEX,
            &freq_hz.to_le_bytes(),
        )
    }
}

impl Device {
    /// Send a device setter through the shared vendor OUT path.
    pub(crate) fn out_setter(
        &self,
        command: Command,
        value: u16,
        index: u16,
        payload: &[u8],
    ) -> Result<()> {
        crate::transfer::vendor_out(self.usb_handle(), command, value, index, payload)
    }

    /// The IN-with-status pattern most C setters share: a 1-byte read
    /// with the value in `wIndex`, `result < 1` mapping to the libusb
    /// error.
    pub(crate) fn in_setter(&self, command: Command, index: u16) -> Result<()> {
        in_setter(self.usb_handle(), command, index)
    }

    fn apply_gain(&self, settings: &[GainSetting]) -> Result<()> {
        let _guard = self.gain_lock.lock().map_err(|_| Error::Thread)?;
        for setting in settings {
            let (command, index) = match *setting {
                GainSetting::Lna(value) => (Command::SetLnaGain, value.min(LNA_GAIN_MAX)),
                GainSetting::Mixer(value) => (Command::SetMixerGain, value.min(MIXER_GAIN_MAX)),
                GainSetting::Vga(value) => (Command::SetVgaGain, value.min(VGA_GAIN_MAX)),
                GainSetting::LnaAgc(enabled) => (Command::SetLnaAgc, u8::from(enabled)),
                GainSetting::MixerAgc(enabled) => (Command::SetMixerAgc, u8::from(enabled)),
            };
            self.in_setter(command, u16::from(index))?;
        }
        Ok(())
    }

    /// `airspy_set_lna_gain` (0–[`LNA_GAIN_MAX`]; larger values clamp,
    /// like C).
    /// Leaves LNA AGC unchanged. Use [`Device::set_manual_gain`] to
    /// disable both AGCs and set all three gains after opening a device.
    pub fn set_lna_gain(&self, value: u8) -> Result<()> {
        self.apply_gain(&[GainSetting::Lna(value)])
    }

    /// `airspy_set_mixer_gain` (0–[`MIXER_GAIN_MAX`]; larger values
    /// clamp, like C).
    /// Leaves mixer AGC unchanged. See [`Device::set_manual_gain`].
    pub fn set_mixer_gain(&self, value: u8) -> Result<()> {
        self.apply_gain(&[GainSetting::Mixer(value)])
    }

    /// `airspy_set_vga_gain` (0–[`VGA_GAIN_MAX`]; larger values clamp,
    /// like C).
    pub fn set_vga_gain(&self, value: u8) -> Result<()> {
        self.apply_gain(&[GainSetting::Vga(value)])
    }

    /// `airspy_set_lna_agc`.
    pub fn set_lna_agc(&self, enabled: bool) -> Result<()> {
        self.apply_gain(&[GainSetting::LnaAgc(enabled)])
    }

    /// `airspy_set_mixer_agc`.
    pub fn set_mixer_agc(&self, enabled: bool) -> Result<()> {
        self.apply_gain(&[GainSetting::MixerAgc(enabled)])
    }

    /// Disable automatic gain control on both tuner stages and set the
    /// LNA (0–[`LNA_GAIN_MAX`]), mixer (0–[`MIXER_GAIN_MAX`]) and VGA
    /// (0–[`VGA_GAIN_MAX`]) gains. Larger values clamp.
    ///
    /// The R2 can retain AGC across opens. Writing individual gain values
    /// alone leaves those mode bits unchanged. This uses the same sequence
    /// as the linearity and sensitivity presets.
    ///
    /// All gain and AGC setters on this device wait for the entire
    /// sequence. A failed USB request stops it immediately and releases
    /// the lock. Earlier changes can remain in effect without rollback.
    /// Reapply a complete setting to restore a known configuration.
    /// If a panic poisons the lock, subsequent gain and AGC calls return
    /// [`Error::Thread`] until the device is reopened.
    pub fn set_manual_gain(&self, lna: u8, mixer: u8, vga: u8) -> Result<()> {
        self.apply_gain(&[
            GainSetting::MixerAgc(false),
            GainSetting::LnaAgc(false),
            GainSetting::Vga(vga),
            GainSetting::Mixer(mixer),
            GainSetting::Lna(lna),
        ])
    }

    /// The shared composite-gain sequence of `airspy_set_linearity_gain`
    /// and `airspy_set_sensitivity_gain`: clamp, reverse the index,
    /// disable both AGCs, then write the three table gains.
    fn set_composite_gain(
        &self,
        value: u8,
        vga: &[u8; GAIN_COUNT],
        mixer: &[u8; GAIN_COUNT],
        lna: &[u8; GAIN_COUNT],
    ) -> Result<()> {
        let clamped = usize::from(value.min(PRESET_GAIN_MAX));
        let idx = GAIN_COUNT - 1 - clamped;
        self.set_manual_gain(lna[idx], mixer[idx], vga[idx])
    }

    /// `airspy_set_linearity_gain` (0–[`LINEARITY_GAIN_MAX`]; larger
    /// values clamp, like C).
    /// Uses the serialization and failure rules of [`Device::set_manual_gain`].
    pub fn set_linearity_gain(&self, value: u8) -> Result<()> {
        self.set_composite_gain(
            value,
            &LINEARITY_VGA_GAINS,
            &LINEARITY_MIXER_GAINS,
            &LINEARITY_LNA_GAINS,
        )
    }

    /// `airspy_set_sensitivity_gain` (0–[`SENSITIVITY_GAIN_MAX`];
    /// larger values clamp, like C).
    /// Uses the serialization and failure rules of [`Device::set_manual_gain`].
    pub fn set_sensitivity_gain(&self, value: u8) -> Result<()> {
        self.set_composite_gain(
            value,
            &SENSITIVITY_VGA_GAINS,
            &SENSITIVITY_MIXER_GAINS,
            &SENSITIVITY_LNA_GAINS,
        )
    }

    /// Toggle the bias tee (`airspy_set_rf_bias` — a GPIO write to
    /// port 1 pin 13).
    pub fn set_rf_bias(&self, enabled: bool) -> Result<()> {
        self.gpio_write(GpioPort::Port1, GpioPin::Pin13, u8::from(enabled))
    }

    /// Toggle 12-bit packed transfers (`airspy_set_packing`). Refused
    /// with [`Error::Busy`] while streaming or until pending async cleanup
    /// has been collected with `finish_async_rx().await` or [`Device::stop_rx`].
    ///
    /// The driver sizes buffers on the next [`Device::start_rx`]. If the
    /// command fails, retry the setter or let the next start restore the
    /// unpacked default before it reads any samples.
    pub fn set_packing(&mut self, enabled: bool) -> Result<()> {
        if self.rx_format_busy() {
            return Err(Error::Busy);
        }
        let result = self.in_setter(Command::SetPacking, u16::from(enabled));
        match result {
            Ok(()) => self.packing_enabled = Some(enabled),
            // An unsupported request was rejected. Preserve the last
            // known mode, including the default for older firmware.
            Err(Error::Transfer(nusb::transfer::TransferError::Stall)) => {}
            // The device may apply the change before a lost status reply.
            Err(_) => self.packing_enabled = None,
        }
        result
    }
}

#[cfg(test)]
pub(crate) mod tests {
    mod gain;
    mod limits;

    use std::sync::Arc;

    use crate::device::Device;
    use crate::transport::mock::{MockTransport, WriteCompletion::SyntheticLength, wire};

    /// A Device over a mock transport, with construction-time traffic
    /// (rate query and packing setup) already drained.
    pub(crate) fn mock_device() -> (Arc<MockTransport>, Device) {
        let transport = Arc::new(MockTransport::default());
        let device = transport.open_device();
        transport.take_recorded();
        (transport, device)
    }

    #[test]
    fn freq_payload_is_little_endian() {
        // set_freq_params.freq_hz = TO_LE(freq_hz): 100 MHz on the
        // wire is 00 E1 F5 05.
        assert_eq!(100_000_000u32.to_le_bytes(), [0x00, 0xE1, 0xF5, 0x05]);
    }

    #[test]
    fn set_freq_wire_contract() {
        // The full airspy_set_freq transfer: bmRequestType 0x40,
        // bRequest AIRSPY_SET_FREQ (13), zero wValue/wIndex, 4-byte
        // little-endian payload, LIBUSB_CTRL_TIMEOUT_MS.
        let (transport, device) = mock_device();
        device.set_freq(100_000_000).expect("set_freq");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        assert_eq!(c.request_type, wire::VENDOR_OUT);
        assert_eq!(c.request, wire::SET_FREQ);
        assert_eq!((c.value, c.index), (0, 0));
        assert_eq!(c.data, vec![0x00, 0xE1, 0xF5, 0x05]);
        assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
    }

    #[test]
    fn set_freq_short_write_maps_to_length_mismatch() {
        let (transport, device) = mock_device();
        transport.script_writes(vec![Ok(SyntheticLength(2))]); // 2 of 4 bytes
        let err = device.set_freq(1).expect_err("short write");
        assert!(matches!(
            err,
            crate::Error::TransferLengthMismatch {
                expected: 4,
                actual: 2
            }
        ));
    }

    #[test]
    fn set_freq_usb_error_passes_through() {
        let (transport, device) = mock_device();
        transport.script_writes(vec![Err(nusb::transfer::TransferError::Stall)]);
        let err = device.set_freq(1).expect_err("usb error");
        assert!(matches!(
            err,
            crate::Error::Transfer(nusb::transfer::TransferError::Stall)
        ));
    }

    #[test]
    fn stop_rx_sends_receiver_off_even_without_stream() {
        // airspy_stop_rx sends RECEIVER_MODE_OFF unconditionally.
        let (transport, mut device) = mock_device();
        device.stop_rx().expect("stop");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        assert_eq!(c.request_type, wire::VENDOR_OUT);
        assert_eq!(c.request, wire::RECEIVER_MODE);
        assert_eq!(c.value, wire::RECEIVER_MODE_OFF);
        assert_eq!(c.index, 0);
        assert_eq!(c.data, []);
        assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
    }

    /// The IN-with-status pattern most setters use: one `read_control`
    /// with the value in wIndex and a 1-byte status buffer.
    pub(crate) fn assert_in_setter(
        c: &crate::transport::mock::ControlCall,
        request: u8,
        index: u16,
    ) {
        assert_eq!(c.request_type, wire::VENDOR_IN);
        assert_eq!(c.request, request);
        assert_eq!((c.value, c.index), (0, index));
        assert_eq!(c.data.len(), 1);
        assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
    }

    #[test]
    fn gain_setters_clamp_like_c() {
        let (transport, device) = mock_device();
        // LNA clamps to 14; mixer and VGA clamp to 15.
        transport.script_reads(vec![Ok(vec![0u8]); 3]);
        device.set_lna_gain(200).expect("lna");
        device.set_mixer_gain(200).expect("mixer");
        device.set_vga_gain(200).expect("vga");
        let calls = transport.take_recorded();
        assert_in_setter(&calls[0], wire::SET_LNA_GAIN, 14);
        assert_in_setter(&calls[1], wire::SET_MIXER_GAIN, 15);
        assert_in_setter(&calls[2], wire::SET_VGA_GAIN, 15);
    }

    #[test]
    fn agc_setters_send_bool_as_byte() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8]); 2]);
        device.set_lna_agc(true).expect("lna agc");
        device.set_mixer_agc(false).expect("mixer agc");
        let calls = transport.take_recorded();
        assert_in_setter(&calls[0], wire::SET_LNA_AGC, 1);
        assert_in_setter(&calls[1], wire::SET_MIXER_AGC, 0);
    }

    #[test]
    fn manual_gain_disables_both_agcs_before_setting_individual_gains() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0]); 5]);
        device.set_manual_gain(9, 6, 10).expect("manual");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 5);
        assert_in_setter(&calls[0], wire::SET_MIXER_AGC, 0);
        assert_in_setter(&calls[1], wire::SET_LNA_AGC, 0);
        assert_in_setter(&calls[2], wire::SET_VGA_GAIN, 10);
        assert_in_setter(&calls[3], wire::SET_MIXER_GAIN, 6);
        assert_in_setter(&calls[4], wire::SET_LNA_GAIN, 9);
    }

    #[test]
    fn linearity_gain_runs_c_sequence_with_table_values() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8]); 5]);
        // value 0 -> reversed index 21: vga 4, mixer 0, lna 0.
        device.set_linearity_gain(0).expect("linearity");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 5);
        assert_in_setter(&calls[0], wire::SET_MIXER_AGC, 0);
        assert_in_setter(&calls[1], wire::SET_LNA_AGC, 0);
        assert_in_setter(&calls[2], wire::SET_VGA_GAIN, 4);
        assert_in_setter(&calls[3], wire::SET_MIXER_GAIN, 0);
        assert_in_setter(&calls[4], wire::SET_LNA_GAIN, 0);
    }

    #[test]
    fn sensitivity_gain_clamps_and_uses_its_tables() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8]); 5]);
        // Any value >= 22 clamps to 21 -> reversed index 0:
        // vga 13, mixer 12, lna 14.
        device.set_sensitivity_gain(200).expect("sensitivity");
        let calls = transport.take_recorded();
        assert_in_setter(&calls[2], wire::SET_VGA_GAIN, 13);
        assert_in_setter(&calls[3], wire::SET_MIXER_GAIN, 12);
        assert_in_setter(&calls[4], wire::SET_LNA_GAIN, 14);
    }

    #[test]
    fn rf_bias_writes_gpio_port1_pin13() {
        let (transport, device) = mock_device();
        device.set_rf_bias(true).expect("bias");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        assert_eq!(c.request_type, wire::VENDOR_OUT);
        assert_eq!(c.request, wire::GPIO_WRITE);
        assert_eq!(c.value, 1);
        // port 1 << 5 | pin 13 = 45.
        assert_eq!(c.index, 45);
        assert_eq!(c.data, []);
    }

    #[test]
    fn set_packing_busy_while_streaming() {
        use crate::transport::mock::BulkRead;
        let (transport, mut device) = mock_device();
        transport.script_bulk(vec![BulkRead::WaitForStop]);
        device
            .set_sample_type(crate::commands::SampleType::Raw)
            .expect("type");
        device.start_rx(|_| true).expect("start");
        assert!(matches!(device.set_packing(true), Err(crate::Error::Busy)));
        device.stop_rx().expect("stop");
        assert_eq!(
            device.packing_enabled,
            Some(false),
            "flag untouched on Busy"
        );
    }

    #[test]
    fn in_setter_zero_length_status_maps_to_length_mismatch() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![])]); // 0 of 1 status byte
        let err = device.set_lna_gain(1).expect_err("short status");
        assert!(matches!(
            err,
            crate::Error::TransferLengthMismatch {
                expected: 1,
                actual: 0
            }
        ));
    }

    #[test]
    fn failed_packing_change_requires_a_fresh_default() {
        use nusb::transfer::TransferError;
        let (transport, mut device) = mock_device();
        transport.script_reads(vec![
            Err(TransferError::Fault),
            Err(TransferError::Stall),
            Ok(b"AirSpy NOS v1.0.0-rc10".to_vec()),
            Ok(vec![0]),
        ]);
        assert!(device.set_packing(true).is_err());
        assert!(device.stream_packing().is_err());
        assert!(!device.stream_packing().expect("restore unpacked mode"));
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 4);
        assert_in_setter(&calls[0], wire::SET_PACKING, 1);
        assert_in_setter(&calls[1], wire::SET_PACKING, 0);
        assert_eq!(calls[2].request, wire::VERSION_STRING_READ);
        assert_in_setter(&calls[3], wire::SET_PACKING, 0);
    }

    #[test]
    fn set_packing_updates_flag_and_wire() {
        let (transport, mut device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8])]);
        device.set_packing(true).expect("packing");
        assert_eq!(device.packing_enabled, Some(true));
        assert_in_setter(&transport.take_recorded()[0], wire::SET_PACKING, 1);
    }
}
