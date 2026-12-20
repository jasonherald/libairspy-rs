use std::sync::Arc;

use super::*;
use crate::commands::SampleType;
use crate::control::tests::{assert_in_setter, mock_device};
use crate::transport::mock::{MockTransport, wire};

#[test]
fn fallback_table_matches_c() {
    // airspy_open_init's fallback when the firmware rate query
    // fails: {10000000, 2500000}.
    assert_eq!(FALLBACK_SAMPLERATES, [10_000_000, 2_500_000]);
}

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

#[test]
fn samplerate_words_parse_little_endian() {
    let mut raw = Vec::new();
    raw.extend_from_slice(&10_000_000u32.to_le_bytes());
    raw.extend_from_slice(&2_500_000u32.to_le_bytes());
    assert_eq!(samplerates_from_le_bytes(&raw), vec![10_000_000, 2_500_000]);
}

#[test]
fn partial_trailing_word_is_dropped() {
    // Only complete words actually transferred are surfaced; C
    // would leave the tail of its malloc'd buffer uninitialized.
    let mut raw = Vec::new();
    raw.extend_from_slice(&6_000_000u32.to_le_bytes());
    raw.extend_from_slice(&[0x01, 0x02]);
    assert_eq!(samplerates_from_le_bytes(&raw), vec![6_000_000]);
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
fn live_rate_change_preserves_the_bulk_endpoint_and_reports_a_failed_set() {
    use crate::transport::mock::BulkRead;
    use nusb::transfer::TransferError;

    let (transport, mut device) = device_with_rates(&[6_000_000, 3_000_000]);
    device.set_sample_type(SampleType::Int16Real).expect("real");
    transport.script_bulk(vec![BulkRead::WaitForStop]);
    device.start_rx(|_| true).expect("start");
    transport.take_recorded();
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
