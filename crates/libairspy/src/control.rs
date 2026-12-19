//! Device control-surface setters, ported from `airspy.c`.

use crate::commands::{Command, GpioPin, GpioPort};
use crate::device::{Device, MIN_SAMPLERATE_BY_VALUE};
use crate::error::{Error, Result};
use crate::stream::BULK_ENDPOINT;
use crate::transfer::{NO_WINDEX, NO_WVALUE};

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

/// `airspy_set_lna_gain`'s clamp bound.
const LNA_GAIN_MAX: u8 = 14;
/// `airspy_set_mixer_gain` / `airspy_set_vga_gain`'s clamp bound.
const MIXER_VGA_GAIN_MAX: u8 = 15;

impl Device {
    /// Tune the receiver (`airspy_set_freq`): the target frequency in
    /// Hz travels as a 4-byte little-endian payload (`set_freq_params_t`
    /// with `TO_LE`, airspy.c).
    ///
    /// The C header documents 24 MHz – 1.75 GHz as the valid range but
    /// the library does not enforce it, and neither does this port —
    /// the firmware is the authority.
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
    /// The OUT pattern shared by `set_freq` and the GPIO writes: send
    /// the payload and require the exact transferred length (C's
    /// `result != length` checks).
    pub(crate) fn out_setter(
        &self,
        command: Command,
        value: u16,
        index: u16,
        payload: &[u8],
    ) -> Result<()> {
        let n = self.vendor_out(command, value, index, payload)?;
        if n != payload.len() {
            return Err(Error::TransferLengthMismatch {
                expected: payload.len(),
                actual: n,
            });
        }
        Ok(())
    }

    /// The IN-with-status pattern most C setters share: a 1-byte read
    /// with the value in `wIndex`, `result < 1` mapping to the libusb
    /// error.
    fn in_setter(&self, command: Command, index: u16) -> Result<()> {
        let mut status = [0u8; 1];
        let n = self.vendor_in(command, NO_WVALUE, index, &mut status)?;
        if n < status.len() {
            return Err(Error::TransferLengthMismatch {
                expected: status.len(),
                actual: n,
            });
        }
        Ok(())
    }

    /// Select a zero-based table index or an output rate in Hz.
    /// Values at or above [`MIN_SAMPLERATE_BY_VALUE`] are literal Hz.
    /// Call [`Device::set_sample_type`] first.
    ///
    /// Literal Hz select the first matching entry in [`Device::samplerates`]
    /// for the active type. C's `airspy_set_samplerate` always searches the
    /// undoubled IQ table, which can select twice the requested rate for
    /// real or RAW output. To select a particular firmware entry across
    /// sample types, pass its index.
    ///
    /// Rates absent from the active table use the firmware's kHz request.
    /// This uses twice the output rate for IQ and the output rate itself
    /// for real and RAW. Support for these requests depends on firmware.
    pub fn set_samplerate(&self, samplerate: u32) -> Result<()> {
        let mut value = samplerate;
        if value >= MIN_SAMPLERATE_BY_VALUE {
            if let Some(i) = self.output_rates().position(|rate| rate == value) {
                value = u32::try_from(i).map_err(|_| Error::InvalidParam)?;
            } else {
                if self.sample_type().is_iq() {
                    value = value.wrapping_mul(2);
                }
                value /= 1000;
            }
        }
        // C clears the bulk endpoint halt before the request and ignores
        // the result. nusb's Endpoint::clear_halt claims the endpoint and
        // must NOT run while transfers are in flight on it, so we skip the
        // clear while streaming: a running stream is not halted, and
        // resetting its host data toggle mid-flight would corrupt it
        // (issue #75, finding #2). The common case — set the rate before
        // start_rx — is unaffected. Like C, the clear's result is ignored.
        if !self.is_streaming() {
            let _ = self.usb_handle().clear_halt(BULK_ENDPOINT);
        }
        // C passes the u32 into libusb's u16 wIndex — same truncation.
        #[allow(clippy::cast_possible_truncation)]
        self.in_setter(Command::SetSamplerate, value as u16)
    }

    /// `airspy_set_lna_gain` (0–14; larger values clamp, like C).
    /// Leaves LNA AGC unchanged. Use [`Device::set_manual_gain`] to
    /// disable both AGCs and set all three gains after opening a device.
    pub fn set_lna_gain(&self, value: u8) -> Result<()> {
        self.in_setter(Command::SetLnaGain, u16::from(value.min(LNA_GAIN_MAX)))
    }

    /// `airspy_set_mixer_gain` (0–15; larger values clamp, like C).
    /// Leaves mixer AGC unchanged. See [`Device::set_manual_gain`].
    pub fn set_mixer_gain(&self, value: u8) -> Result<()> {
        self.in_setter(
            Command::SetMixerGain,
            u16::from(value.min(MIXER_VGA_GAIN_MAX)),
        )
    }

    /// `airspy_set_vga_gain` (0–15; larger values clamp, like C).
    pub fn set_vga_gain(&self, value: u8) -> Result<()> {
        self.in_setter(
            Command::SetVgaGain,
            u16::from(value.min(MIXER_VGA_GAIN_MAX)),
        )
    }

    /// `airspy_set_lna_agc`.
    pub fn set_lna_agc(&self, enabled: bool) -> Result<()> {
        self.in_setter(Command::SetLnaAgc, u16::from(enabled))
    }

    /// `airspy_set_mixer_agc`.
    pub fn set_mixer_agc(&self, enabled: bool) -> Result<()> {
        self.in_setter(Command::SetMixerAgc, u16::from(enabled))
    }

    /// Disable automatic gain control on both tuner stages and set the
    /// LNA (0–14), mixer (0–15) and VGA (0–15) gains. Larger values clamp.
    ///
    /// The R2 can retain AGC across opens. Writing individual gain values
    /// alone leaves those mode bits unchanged. This uses the same sequence
    /// as the linearity and sensitivity presets. A failed USB request stops
    /// the sequence and can leave earlier changes in effect.
    pub fn set_manual_gain(&self, lna: u8, mixer: u8, vga: u8) -> Result<()> {
        self.set_mixer_agc(false)?;
        self.set_lna_agc(false)?;
        self.set_vga_gain(vga)?;
        self.set_mixer_gain(mixer)?;
        self.set_lna_gain(lna)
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
        let clamped = usize::from(value).min(GAIN_COUNT - 1);
        let idx = GAIN_COUNT - 1 - clamped;
        self.set_manual_gain(lna[idx], mixer[idx], vga[idx])
    }

    /// `airspy_set_linearity_gain` (0–21).
    pub fn set_linearity_gain(&self, value: u8) -> Result<()> {
        self.set_composite_gain(
            value,
            &LINEARITY_VGA_GAINS,
            &LINEARITY_MIXER_GAINS,
            &LINEARITY_LNA_GAINS,
        )
    }

    /// `airspy_set_sensitivity_gain` (0–21).
    pub fn set_sensitivity_gain(&self, value: u8) -> Result<()> {
        self.set_composite_gain(
            value,
            &SENSITIVITY_VGA_GAINS,
            &SENSITIVITY_MIXER_GAINS,
            &SENSITIVITY_LNA_GAINS,
        )
    }

    /// Write a GPIO level (`airspy_gpio_write`): `wValue` carries the
    /// level (0 or 1), `wIndex` packs `port << 5 | pin`.
    pub fn gpio_write(&self, port: GpioPort, pin: GpioPin, value: u8) -> Result<()> {
        let port_pin = u16::from((port as u8) << 5 | pin as u8);
        self.out_setter(Command::GpioWrite, u16::from(value), port_pin, &[])
    }

    /// Toggle the bias tee (`airspy_set_rf_bias` — a GPIO write to
    /// port 1 pin 13).
    pub fn set_rf_bias(&self, enabled: bool) -> Result<()> {
        self.gpio_write(GpioPort::Port1, GpioPin::Pin13, u8::from(enabled))
    }

    /// Toggle 12-bit packed transfers (`airspy_set_packing`). Refused
    /// with [`Error::Busy`] while streaming, like C.
    ///
    /// The driver sizes buffers on the next [`Device::start_rx`]. If the
    /// command fails, retry the setter or let the next start restore the
    /// unpacked default before it reads any samples.
    pub fn set_packing(&mut self, enabled: bool) -> Result<()> {
        if self.is_streaming() {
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
    use std::sync::Arc;

    use crate::device::Device;
    use crate::transport::mock::{MockTransport, wire};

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
        transport.script_writes(vec![Ok(vec![0u8; 2])]); // 2 of 4 bytes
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
    fn board_id_read_wire_contract_and_value() {
        let (transport, device) = mock_device();
        // Non-zero id: proves response bytes actually reach the
        // caller (a zeroed buffer can't fake it).
        transport.script_reads(vec![Ok(vec![0x42u8])]);
        let id = device.board_id().expect("board id");
        assert_eq!(id, 0x42);
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        assert_eq!(c.request_type, wire::VENDOR_IN);
        assert_eq!(c.request, wire::BOARD_ID_READ);
        assert_eq!((c.value, c.index), (0, 0));
        assert_eq!(c.data.len(), 1);
        assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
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

    fn device_with_rates(rates: &[u32]) -> (Arc<MockTransport>, Device) {
        let transport = Arc::new(MockTransport::default());
        // Count query (4 bytes LE) then the rate list.
        let count = u32::try_from(rates.len()).expect("test table size");
        transport.script_reads(vec![
            Ok(count.to_le_bytes().to_vec()),
            Ok(rates.iter().flat_map(|r| r.to_le_bytes()).collect()),
            Ok(vec![0]),
        ]);
        let device = Device::from_transport(Arc::clone(&transport) as Arc<_>);
        (transport, device)
    }

    #[test]
    fn from_transport_caches_scripted_samplerates() {
        let (transport, device) = device_with_rates(&[6_000_000, 3_000_000]);
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].request, wire::GET_SAMPLERATES);
        assert_eq!(calls[1].request, wire::GET_SAMPLERATES);
        assert_in_setter(&calls[2], wire::SET_PACKING, 0);
        // Default type is Float32Iq: rates undoubled.
        assert_eq!(device.samplerates(), vec![6_000_000, 3_000_000]);
    }

    #[test]
    fn from_transport_falls_back_when_query_fails() {
        // Construct directly so the construction-time recording is
        // retained: the fallback must be reached BECAUSE the firmware
        // query failed, not silently.
        let transport = Arc::new(MockTransport::default());
        let device = transport.open_device();
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_in_setter(&calls[1], wire::SET_PACKING, 0);
        assert_eq!(calls[0].request, wire::GET_SAMPLERATES);
        // The C fallback pair, undoubled for the IQ default; asserted
        // against the independent wire transcription so production
        // drift is caught.
        assert_eq!(device.samplerates(), wire::FALLBACK_SAMPLERATES.to_vec());
    }

    /// The IN-with-status pattern most setters use: one `read_control`
    /// with the value in wIndex and a 1-byte status buffer.
    fn assert_in_setter(c: &crate::transport::mock::ControlCall, request: u8, index: u16) {
        assert_eq!(c.request_type, wire::VENDOR_IN);
        assert_eq!(c.request, request);
        assert_eq!((c.value, c.index), (0, index));
        assert_eq!(c.data.len(), 1);
        assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
    }

    /// `airspy_set_samplerate` clears the bulk-endpoint halt (host-toggle
    /// reset, issue #75) BEFORE the `SET_SAMPLERATE` control transfer. The
    /// mock records that clear as a sentinel so its presence and ordering
    /// are observable.
    fn assert_clear_halt(c: &crate::transport::mock::ControlCall) {
        assert_eq!(c.request, wire::CLEAR_HALT_MARKER);
        assert_eq!(c.index, u16::from(crate::stream::BULK_ENDPOINT));
    }

    #[test]
    fn advertised_rates_and_indices_select_the_same_firmware_entry() {
        use crate::commands::SampleType;

        // The first IQ rate is also the second real/RAW rate. Check
        // literal Hz before and after changing formats on the same handle.
        let iq = [6_000_000, 3_000_000];
        let real = [12_000_000, 6_000_000];
        let (transport, mut device) = device_with_rates(&iq);
        transport.take_recorded();
        let cases = [
            (SampleType::Float32Iq, iq),
            (SampleType::Int16Real, real),
            (SampleType::Int16Iq, iq),
            (SampleType::Float32Real, real),
            (SampleType::Uint16Real, real),
            (SampleType::Raw, real),
        ];
        assert_eq!(cases.len(), usize::from(SampleType::COUNT));
        for (format, expected) in cases {
            device.set_sample_type(format).expect("sample type");
            let advertised = device.samplerates();
            assert_eq!(advertised, expected);
            // Check the overlapping 6 MHz real rate first.
            for (slot, hz) in advertised.into_iter().enumerate().rev() {
                let index = u16::try_from(slot).expect("rate index");
                for request in [u32::from(index), hz] {
                    transport.script_reads(vec![Ok(vec![1])]);
                    device.set_samplerate(request).expect("select rate");
                    let calls = transport.take_recorded();
                    assert_eq!(calls.len(), 2);
                    assert_clear_halt(&calls[0]);
                    assert_eq!(calls[1].index, index, "{format:?} {request} ({hz} Hz)");
                    assert_in_setter(&calls[1], wire::SET_SAMPLERATE, index);
                }
            }
        }
    }

    #[test]
    fn advertised_one_million_hz_uses_its_index_at_the_literal_threshold() {
        let (transport, device) = device_with_rates(&[6_000_000, 1_000_000]);
        transport.take_recorded();
        transport.script_reads(vec![Ok(vec![1])]);
        device.set_samplerate(1_000_000).expect("1 MHz");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 1);
    }

    #[test]
    fn real_rate_matching_only_an_iq_entry_uses_literal_khz() {
        let (transport, mut device) = device_with_rates(&[6_000_000, 3_000_000]);
        transport.take_recorded();
        device
            .set_sample_type(crate::commands::SampleType::Int16Real)
            .expect("real");
        // 3 MHz is absent from [12 MHz, 6 MHz]. Index 1 would select 6 MHz.
        transport.script_reads(vec![Ok(vec![1])]);
        device.set_samplerate(3_000_000).expect("off-table rate");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 3_000);
    }

    #[test]
    fn set_samplerate_by_index_matches_table() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8])]);
        // 2_500_000 is index 1 of the fallback table.
        device.set_samplerate(2_500_000).expect("set");
        let calls = transport.take_recorded();
        // clear_halt first, then the samplerate setter (C order).
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 1);
    }

    #[test]
    fn set_samplerate_by_value_scales_for_iq() {
        let (transport, mut device) = mock_device();
        // Default type is Float32Iq: an off-table rate doubles then
        // divides by 1000 (6 MHz -> 12000).
        transport.script_reads(vec![Ok(vec![0u8])]);
        device.set_samplerate(6_000_000).expect("set");
        let calls = transport.take_recorded();
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 12_000);

        // A real (non-IQ) type skips the doubling (6 MHz -> 6000).
        device
            .set_sample_type(crate::commands::SampleType::Int16Real)
            .expect("type");
        transport.script_reads(vec![Ok(vec![0u8])]);
        device.set_samplerate(6_000_000).expect("set");
        let calls = transport.take_recorded();
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 6_000);
    }

    #[test]
    fn set_samplerate_small_values_are_raw_indices() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![0u8])]);
        device.set_samplerate(0).expect("set");
        let calls = transport.take_recorded();
        assert_clear_halt(&calls[0]);
        assert_in_setter(&calls[1], wire::SET_SAMPLERATE, 0);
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
    fn manual_gain_stops_at_the_first_failed_request() {
        use nusb::transfer::TransferError;

        for failed in 0..5 {
            let (transport, device) = mock_device();
            let mut replies = vec![Ok(vec![0]); 5];
            replies[failed] = Err(TransferError::Stall);
            transport.script_reads(replies);
            assert!(matches!(
                device.set_manual_gain(9, 6, 10),
                Err(crate::Error::Transfer(TransferError::Stall))
            ));
            assert_eq!(transport.take_recorded().len(), failed + 1);
        }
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
