use super::*;
use crate::transport::mock::ControlCall;

type Reply = core::result::Result<Vec<u8>, TransferError>;

fn assert_read(call: &ControlCall, request: u8, index: u16, bytes: usize) {
    assert_eq!(call.request_type, wire::VENDOR_IN);
    assert_eq!(call.request, request);
    assert_eq!((call.value, call.index), (0, index));
    assert_eq!(call.data.len(), bytes);
    assert_eq!(call.timeout, wire::CTRL_TIMEOUT);
}

/// Failed discovery must not configure packing, select a rate or start RX.
fn failed_probe(replies: Vec<Reply>) -> Error {
    let count = replies.len();
    let version_probe = matches!(replies.first(), Some(Err(TransferError::Stall)));
    let transport = Arc::new(MockTransport::default());
    transport.script_reads(replies);
    let mut device = Device::from_transport(transport.clone());
    let err = device.try_samplerates().expect_err("invalid discovery");
    assert_eq!(device.samplerates(), Vec::<u32>::new());
    assert!(!device.samplerates_inferred());
    for failure in [
        device.set_samplerate(0).expect_err("index"),
        device.select_samplerate(6_000_000).expect_err("literal"),
        device.prepare_rx().expect_err("prepare RX"),
        device.start_rx(|_| true).expect_err("RX"),
    ] {
        assert_eq!(failure.to_string(), err.to_string());
    }
    assert!(!device.is_streaming());
    drop(device);
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), count, "{calls:?}");
    assert_read(&calls[0], wire::GET_SAMPLERATES, 0, 4);
    if let Some(second) = calls.get(1) {
        if version_probe {
            assert_read(second, wire::VERSION_STRING_READ, 0, wire::VERSION_BYTES);
        } else {
            assert_read(second, wire::GET_SAMPLERATES, 2, 8);
        }
    }
    err
}

#[test]
fn count_must_be_a_complete_little_endian_word() {
    for len in 0..4 {
        let err = failed_probe(vec![Ok(2_u32.to_le_bytes()[..len].to_vec())]);
        assert!(
            matches!(err, Error::TransferLengthMismatch { expected: 4, actual } if actual == len)
        );
    }
}

#[test]
fn impossible_count_is_rejected_before_requesting_a_table() {
    for count in [0_u32, 65, 16_384, 65_537, u32::MAX] {
        let err = failed_probe(vec![Ok(count.to_le_bytes().to_vec())]);
        assert!(matches!(err, Error::InvalidSamplerateCount { count: actual } if actual == count));
        assert_eq!(err.name(), "AIRSPY_ERROR_LIBUSB");
        assert_eq!(err.code(), -1000);
        assert!(err.to_string().contains(&count.to_string()));
    }
}

#[test]
fn incomplete_tables_never_publish_whole_or_partial_prefixes() {
    let bytes = [6_000_000_u32, 3_000_000].map(u32::to_le_bytes).concat();
    for len in 0..bytes.len() {
        let err = failed_probe(vec![
            Ok(2_u32.to_le_bytes().to_vec()),
            Ok(bytes[..len].to_vec()),
        ]);
        assert!(
            matches!(err, Error::TransferLengthMismatch { expected: 8, actual } if actual == len)
        );
    }
}

#[test]
fn zero_or_overflowing_iq_rates_reject_the_entire_table() {
    for hz in [0_u32, 1 << 31, 2_150_483_648, u32::MAX] {
        for (index, rates) in [(0, [hz, 3_000_000]), (1, [6_000_000, hz])] {
            let err = failed_probe(vec![
                Ok(2_u32.to_le_bytes().to_vec()),
                Ok(rates.map(u32::to_le_bytes).concat()),
            ]);
            assert!(
                matches!(err, Error::InvalidSamplerate { index: slot, hz: value } if slot == index && value == hz)
            );
            assert_eq!(err.name(), "AIRSPY_ERROR_LIBUSB");
            assert_eq!(err.code(), -1000);
            assert!(
                err.to_string()
                    .contains(&format!("{hz} Hz at index {index}"))
            );
        }
    }
}

#[test]
fn transport_errors_preserve_the_cause_at_either_stage() {
    for error in [
        TransferError::Disconnected,
        TransferError::Fault,
        TransferError::Cancelled,
    ] {
        for replies in [
            vec![Err(error)],
            vec![Ok(2_u32.to_le_bytes().to_vec()), Err(error)],
        ] {
            assert!(matches!(failed_probe(replies), Error::Transfer(e) if e == error));
        }
    }
    let err = failed_probe(vec![
        Ok(2_u32.to_le_bytes().to_vec()),
        Err(TransferError::Stall),
    ]);
    assert!(matches!(err, Error::Transfer(TransferError::Stall)));
}

#[test]
fn a_stall_alone_does_not_identify_legacy_firmware() {
    for version in [
        "",
        "AirSpy NOS ",
        "AirSpy NOS v1.0.0-rc4",
        "AirSpy NOS v1.0.0-rc10-0-g946184a",
        "AirSpy NOS v1.0.0-rc3-1-g123abcd",
        "AirSpy NOS v1.0.0-rc3-0-g",
        "AirSpy NOS v1.0.0-rc3-0-g123abcd-dirty",
        "AirSpy NOS v1.0.0-rc30",
        "custom v1.0.0-rc3",
    ] {
        let err = failed_probe(vec![
            Err(TransferError::Stall),
            Ok(format!("{version}\0").into_bytes()),
        ]);
        assert!(
            matches!(err, Error::Transfer(TransferError::Stall)),
            "{version}"
        );
    }
}

#[test]
fn displayable_version_text_is_not_proof_of_a_legacy_release() {
    let tag = b"AirSpy NOS v1.0.0-rc3";
    let (transport, device) = mock_device();
    transport.script_reads(vec![Ok(tag.to_vec())]);
    assert_eq!(device.version_string().expect("display").as_bytes(), tag);
    assert_read(
        &transport.take_recorded()[0],
        wire::VERSION_STRING_READ,
        0,
        wire::VERSION_BYTES,
    );
    let err = failed_probe(vec![Err(TransferError::Stall), Ok(tag.to_vec())]);
    assert!(matches!(err, Error::Transfer(TransferError::Stall)));
}

#[test]
fn a_truncated_or_malformed_version_cannot_authorize_legacy_rates() {
    let development = b"AirSpy NOS v1.0.0-rc3-1-g123abcd 2015-03-01\0";
    for n in 0..development.len() {
        let err = failed_probe(vec![
            Err(TransferError::Stall),
            Ok(development[..n].to_vec()),
        ]);
        assert!(
            matches!(err, Error::Transfer(TransferError::Stall)),
            "length {n}"
        );
    }
    for reply in [
        b"AirSpy NOS v1.0.0-rc3\0junk\0".as_slice(),
        b"AirSpy NOS v1.0.0-rc3 \xff\0",
        b"AirSpy NOS v1.0.0-rc3-0-g123abcd",
    ] {
        let err = failed_probe(vec![Err(TransferError::Stall), Ok(reply.to_vec())]);
        assert!(matches!(err, Error::Transfer(TransferError::Stall)));
    }
}

#[test]
fn failed_version_probe_propagates_its_own_usb_error() {
    let err = failed_probe(vec![
        Err(TransferError::Stall),
        Err(TransferError::Disconnected),
    ]);
    assert!(matches!(err, Error::Transfer(TransferError::Disconnected)));
}

#[test]
fn rc3_indices_are_inferred_only_after_a_stalled_count_and_release_probe() {
    for version in [
        "AirSpy NOS v1.0.0-rc3\0",
        "AirSpy NOS v1.0.0-rc3-0-g123abcd 2015-03-01\0",
    ] {
        let transport = Arc::new(MockTransport::default());
        transport.script_reads(vec![
            Err(TransferError::Stall),
            Ok(version.as_bytes().to_vec()),
            Err(TransferError::Stall), // rc3 also predates packing
            Ok(version.as_bytes().to_vec()),
        ]);
        let mut device = Device::from_transport(transport.clone());
        assert!(device.samplerates_inferred());
        assert_eq!(
            device.try_samplerates().expect("inferred table"),
            wire::R2_SAMPLERATES
        );
        assert_eq!(device.packing_enabled, Some(false));
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 4);
        assert_read(&calls[0], wire::GET_SAMPLERATES, 0, 4);
        assert_read(&calls[1], wire::VERSION_STRING_READ, 0, wire::VERSION_BYTES);
        assert_in_setter(&calls[2], wire::SET_PACKING, 0);
        assert_read(&calls[3], wire::VERSION_STRING_READ, 0, wire::VERSION_BYTES);
        device.set_sample_type(SampleType::Raw).expect("RAW");
        assert_eq!(device.samplerates(), [20_000_000, 5_000_000]);
        assert_selected(&transport, &device, 5_000_000, 1, 5_000_000);
    }
}

#[test]
fn complete_tables_keep_firmware_order_and_provenance() {
    for iq in [
        wire::R2_SAMPLERATES.as_slice(),
        &[6_000_000, 3_000_000],
        &[10_000_000, 6_000_000, 3_000_000],
    ] {
        let (transport, device) = device_with_rates(iq);
        assert!(!device.samplerates_inferred());
        assert_eq!(device.try_samplerates().expect("reported IQ rates"), iq);
        assert_eq!(device.samplerates(), iq);
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 3);
        assert_read(&calls[0], wire::GET_SAMPLERATES, 0, 4);
        let count = u16::try_from(iq.len()).expect("test table size");
        assert_read(
            &calls[1],
            wire::GET_SAMPLERATES,
            count,
            std::mem::size_of_val(iq),
        );
        assert_in_setter(&calls[2], wire::SET_PACKING, 0);
    }
}

#[test]
fn largest_table_and_doubled_rate_fit_without_truncation() {
    let mut rates = [6_000_000; 64];
    rates[63] = u32::MAX / 2;
    let (transport, mut device) = device_with_rates(&rates);
    assert_read(
        &transport.take_recorded()[1],
        wire::GET_SAMPLERATES,
        64,
        256,
    );
    assert_eq!(device.samplerates(), rates);
    device.set_sample_type(SampleType::Int16Real).expect("real");
    assert_eq!(device.samplerates()[63], u32::MAX - 1);
    assert_selected(&transport, &device, 63, 63, u32::MAX - 1);
}
