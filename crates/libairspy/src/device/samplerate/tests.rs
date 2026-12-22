use std::sync::Arc;

use super::*;
use crate::commands::SampleType;
use crate::control::tests::{assert_in_setter, mock_device};
use crate::transport::mock::{MockTransport, wire};

mod replies;

#[test]
fn non_iq_types_double_the_rates_like_c() {
    let (_, mut device) = mock_device();
    for t in [SampleType::Float32Iq, SampleType::Int16Iq] {
        device.set_sample_type(t).expect("IQ");
        assert_eq!(device.samplerates(), [10_000_000, 2_500_000]);
    }
    for t in [
        SampleType::Float32Real,
        SampleType::Int16Real,
        SampleType::Uint16Real,
        SampleType::Raw,
    ] {
        device.set_sample_type(t).expect("non-IQ");
        assert_eq!(
            device.samplerates(),
            vec![20_000_000, 5_000_000],
            "non-IQ type {t:?} must double"
        );
    }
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
    let device = Device::from_transport(transport.clone());
    (transport, device)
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
fn an_index_can_select_rates_above_the_literal_khz_range() {
    // This unusual firmware entry is valid for the driver. The caller
    // must still check whether its output format can encode the rate (#175).
    const IQ_HZ: u32 = 536_870_912;
    let (transport, mut device) = device_with_rates(&[IQ_HZ]);
    transport.take_recorded();
    device.set_sample_type(SampleType::Float32Iq).expect("IQ");
    assert_selected(&transport, &device, 0, 0, IQ_HZ);
    device
        .set_sample_type(SampleType::Float32Real)
        .expect("real");
    assert_selected(&transport, &device, 0, 0, 1_073_741_824);
}

#[test]
fn advertised_rates_and_indices_select_the_same_firmware_entry() {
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
                assert_selected(&transport, &device, request, index, hz);
            }
        }
    }
}

#[test]
fn live_rate_change_preserves_the_bulk_endpoint_and_reports_a_failed_set() {
    use crate::transport::mock::BulkRead;
    use nusb::transfer::TransferError;

    let (transport, mut device) = device_with_rates(&[6_000_000, 3_000_000]);
    device.set_sample_type(SampleType::Int16Real).expect("real");
    transport.script_bulk(vec![BulkRead::WaitForStop]);
    device.start_rx(|_| true).expect("start");
    transport.take_recorded();
    assert_invalid(&transport, &device, 65_536);
    assert_invalid(&transport, &device, 6_000_001);
    assert!(device.is_streaming());
    transport.script_reads(vec![Err(TransferError::Stall)]);
    assert!(matches!(
        device.set_samplerate(6_000_000),
        Err(Error::Transfer(TransferError::Stall))
    ));
    // While RX owns the endpoint, no clear_halt can precede the setter.
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 1);
    assert_in_setter(&calls[0], wire::SET_SAMPLERATE, 1);
    assert!(device.is_streaming());
    device.stop_rx().expect("stop");
}

fn assert_invalid(transport: &MockTransport, device: &Device, request: u32) {
    let result = device.set_samplerate(request);
    let calls = transport.take_recorded();
    assert!(calls.is_empty(), "{request} unexpectedly issued {calls:?}");
    assert!(
        matches!(result, Err(Error::InvalidParam)),
        "{request} returned {result:?}"
    );
}

fn assert_selected(
    transport: &MockTransport,
    device: &Device,
    request: u32,
    wire_index: u16,
    hz: u32,
) {
    transport.script_reads(vec![Ok(vec![1])]);
    assert_eq!(
        device.select_samplerate(request).expect("select rate"),
        hz,
        "{request}"
    );
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 2);
    assert_clear_halt(&calls[0]);
    assert_in_setter(&calls[1], wire::SET_SAMPLERATE, wire_index);
}

#[test]
fn invalid_requests_never_clear_halt_or_send_a_rate() {
    let (transport, mut device) = device_with_rates(&[6_000_000, 3_000_000]);
    transport.take_recorded();
    for (format, requests) in [
        (
            SampleType::Float32Iq,
            &[
                2,
                63,
                64,
                65_535,
                65_536,
                999_999,
                1_000_001,
                1_000_499,
                32_767_501,
                32_768_000,
                1 << 31,
                u32::MAX,
            ][..],
        ),
        (
            SampleType::Int16Real,
            &[1_000_001, 1_000_500, 65_536_000, u32::MAX],
        ),
        (SampleType::Raw, &[1_000_500, 65_536_000]),
    ] {
        device.set_sample_type(format).expect("sample type");
        for &request in requests {
            assert_invalid(&transport, &device, request);
        }
    }
}

#[test]
fn table_indices_must_fit_the_firmware_index_range_even_for_an_oversized_cache() {
    let (transport, mut device) = mock_device();
    // Exercise the encoder independently of firmware reply validation.
    let mut rates = vec![3_000_000; 65];
    rates[63] = 1_000_002;
    rates[64] = 2_000_000;
    device.supported_samplerates = Ok(SampleRates::Firmware(rates));
    // An advertised rate needs no kHz conversion.
    assert_selected(&transport, &device, 63, 63, 1_000_002);
    assert_selected(&transport, &device, 1_000_002, 63, 1_000_002);
    // USB value 64 already means 64 kHz, even for a literal match.
    assert_invalid(&transport, &device, 64);
    assert_invalid(&transport, &device, 2_000_000);
}

#[test]
fn off_table_requests_must_encode_exact_adc_khz() {
    let (transport, mut device) = device_with_rates(&[6_000_000, 3_000_000]);
    transport.take_recorded();
    for format in [SampleType::Float32Iq, SampleType::Int16Iq] {
        device.set_sample_type(format).expect("IQ");
        assert_selected(&transport, &device, 1_000_000, 2_000, 1_000_000);
        assert_selected(&transport, &device, 1_000_500, 2_001, 1_000_500);
        assert_selected(&transport, &device, 32_767_500, u16::MAX, 32_767_500);
    }
    for format in [
        SampleType::Float32Real,
        SampleType::Int16Real,
        SampleType::Uint16Real,
        SampleType::Raw,
    ] {
        device.set_sample_type(format).expect("real or RAW");
        assert_selected(&transport, &device, 1_000_000, 1_000, 1_000_000);
        assert_selected(&transport, &device, 65_535_000, u16::MAX, 65_535_000);
        assert_invalid(&transport, &device, 65_535_001);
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
    device.set_sample_type(SampleType::Int16Real).expect("real");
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
    // 2_500_000 is index 1 of the R2 table.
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
    device.set_sample_type(SampleType::Int16Real).expect("type");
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
