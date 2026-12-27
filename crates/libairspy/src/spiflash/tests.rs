use super::*;
use crate::control::tests::mock_device;
use crate::transport::mock::{WriteCompletion::SyntheticLength, wire};
use nusb::transfer::TransferError;

mod session;
mod timing;

/// Establish an idle receiver for tests of individual flash requests.
fn idle_device() -> (
    std::sync::Arc<crate::transport::mock::MockTransport>,
    Device,
) {
    let (transport, mut device) = mock_device();
    device.stop_rx().expect("confirm receiver OFF");
    transport.take_recorded();
    (transport, device)
}

#[test]
fn spiflash_erase_variants() {
    let (transport, device) = idle_device();
    device.spiflash_erase().expect("erase");
    device.spiflash_erase_sector(5).expect("sector");
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 2);
    for c in &calls {
        assert_eq!(c.request_type, wire::VENDOR_OUT);
        assert_eq!(c.timeout, wire::FLASH_TIMEOUT);
        assert_eq!(c.data, []);
    }
    assert_eq!(calls[0].request, wire::SPIFLASH_ERASE);
    assert_eq!((calls[0].value, calls[0].index), (0, 0));
    assert_eq!(calls[1].request, wire::SPIFLASH_ERASE_SECTOR);
    assert_eq!((calls[1].value, calls[1].index), (5, 0));
}

#[test]
fn spiflash_write_splits_address_and_validates() {
    let (transport, device) = idle_device();
    device.spiflash_write(0x0A_BCDE, &[1, 2, 3]).expect("write");
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!(c.request_type, wire::VENDOR_OUT);
    assert_eq!(c.request, wire::SPIFLASH_WRITE);
    assert_eq!(c.timeout, wire::FLASH_TIMEOUT);
    // address >> 16 = 0x0A; address & 0xFFFF = 0xBCDE.
    assert_eq!((c.value, c.index), (0x0A, 0xBCDE));
    assert_eq!(c.data, vec![1, 2, 3]);

    // C: address > 0x0FFFFF → AIRSPY_ERROR_INVALID_PARAM, checked
    // before any transfer — nothing may reach the wire.
    assert!(matches!(
        device.spiflash_write(0x10_0000, &[0]),
        Err(crate::Error::InvalidParam)
    ));
    assert_eq!(transport.take_recorded(), []);
}

#[test]
fn spiflash_read_splits_address_and_fills() {
    let (transport, device) = mock_device();
    transport.script_reads(vec![Ok(vec![9, 8, 7, 6])]);
    let mut buf = [0u8; 4];
    device.spiflash_read(0x01_0002, &mut buf).expect("read");
    assert_eq!(buf, [9, 8, 7, 6]);
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!(c.request_type, wire::VENDOR_IN);
    assert_eq!(c.request, wire::SPIFLASH_READ);
    assert_eq!(c.timeout, wire::FLASH_TIMEOUT);
    assert_eq!((c.value, c.index), (0x01, 0x0002));
    assert_eq!(c.data.len(), 4);
}

// Independent wire expectations from common/w25q80bv.h:
// W25Q80BV_NUM_BYTES and W25Q80BV_PAGE_LEN, respectively.
const FLASH_BYTES: u32 = 1_048_576;
const PAGE_BYTES: u32 = 256;
const PAGE: usize = PAGE_BYTES as usize;
const LAST: u32 = FLASH_BYTES - 1;

#[test]
fn full_range_can_span_requests_but_must_fit_before_the_first_one() {
    assert_eq!(CAPACITY, FLASH_BYTES);
    assert_eq!(PAGE_SIZE, PAGE);
    // MAX_SECTOR_SIZE_64KB in airspy_m0/airspy_usb_req.c.
    assert_eq!(SECTOR_SIZE, 65_536);
    validate_range(0, FLASH_BYTES as usize).expect("complete backup");
    validate_range(LAST, 1).expect("last byte");
    validate_range(1, PAGE + 1).expect("chunked operation");
    for (address, length) in [
        (0, 0),
        (FLASH_BYTES, 0),
        (1, FLASH_BYTES as usize),
        (FLASH_BYTES - PAGE_BYTES, PAGE + 1),
        (u32::MAX, 1),
        // An unchecked narrowing conversion would turn this into one byte.
        #[cfg(target_pointer_width = "64")]
        (0, u32::MAX as usize + 2),
        (0, usize::MAX),
    ] {
        assert!(matches!(
            validate_range(address, length),
            Err(Error::InvalidParam)
        ));
    }
}

#[test]
fn invalid_reads_and_writes_never_reach_usb() {
    let (transport, device) = mock_device();
    for (address, length) in [
        (0, 0),
        (LAST, 0),
        (FLASH_BYTES, 0),
        (FLASH_BYTES, 1),
        (LAST, 2),
        (FLASH_BYTES - PAGE_BYTES + 1, PAGE),
        (u32::MAX, 1),
        (u32::MAX - 1, PAGE),
        (0, PAGE + 1),
        (0, usize::from(u16::MAX)),
        (0, usize::from(u16::MAX) + 1),
    ] {
        let mut data = vec![0x5a; length];
        assert!(
            matches!(
                device.spiflash_read(address, &mut data),
                Err(Error::InvalidParam)
            ),
            "read at {address:#x} with length {length}"
        );
        assert!(data.iter().all(|&b| b == 0x5a));
        assert!(
            matches!(
                device.spiflash_write(address, &data),
                Err(Error::InvalidParam)
            ),
            "write at {address:#x} with length {length}"
        );
        assert_eq!(transport.take_recorded(), []);
    }
}

#[test]
fn last_byte_final_page_and_unaligned_page_each_use_one_request() {
    let (transport, device) = idle_device();
    // The reference firmware handles an unaligned start inside
    // w25q80bv_program. The limit is the USB payload, even across pages.
    for (address, size, value, index) in [
        (LAST, 1, 0x0f, 0xffff),
        (0x0f_ff00, PAGE, 0x0f, 0xff00),
        (0x00_ffff, PAGE, 0, 0xffff),
    ] {
        let expected = vec![0xc3; size];
        transport.script_reads(vec![Ok(expected.clone())]);
        let mut data = vec![0; size];
        device.spiflash_read(address, &mut data).expect("read");
        assert_eq!(data, expected);
        device.spiflash_write(address, &data).expect("write");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].request, wire::SPIFLASH_READ);
        assert_eq!(calls[0].data.len(), size);
        assert_eq!(calls[1].request, wire::SPIFLASH_WRITE);
        assert_eq!(calls[1].data, expected);
        for call in calls {
            assert_eq!((call.value, call.index), (value, index));
        }
    }
}

#[test]
fn sector_erase_obeys_both_inclusive_firmware_limits() {
    let (transport, device) = idle_device();
    // MIN_SECTOR and MAX_SECTOR in usb_vendor_request_erase_sector_spiflash.
    for sector in [0, 1, 14, 15, u16::MAX] {
        assert!(matches!(
            device.spiflash_erase_sector(sector),
            Err(Error::InvalidParam)
        ));
    }
    assert_eq!(transport.take_recorded(), []);
    for sector in 2..=13 {
        device.spiflash_erase_sector(sector).expect("valid sector");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].request, wire::SPIFLASH_ERASE_SECTOR);
        assert_eq!((calls[0].value, calls[0].index), (sector, 0));
        assert_eq!(calls[0].data, []);
    }
}

#[test]
fn unsupported_sector_command_does_not_fall_back_to_firmware_erase() {
    let (transport, device) = idle_device();
    transport.script_writes(vec![Err(TransferError::Stall)]);
    assert!(matches!(
        device.spiflash_erase_sector(2),
        Err(Error::Transfer(TransferError::Stall))
    ));
    let calls = transport.take_recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request, wire::SPIFLASH_ERASE_SECTOR);
}

#[test]
fn short_flash_transfers_remain_errors_without_retries() {
    let (transport, device) = idle_device();
    transport.script_reads(vec![Ok(vec![1])]);
    transport.script_writes(vec![Ok(SyntheticLength(1))]);
    let mut buf = [0; 2];
    for result in [
        device.spiflash_read(0, &mut buf),
        device.spiflash_write(0, &buf),
    ] {
        assert!(matches!(
            result,
            Err(Error::TransferLengthMismatch {
                expected: 2,
                actual: 1
            })
        ));
    }
    assert_eq!(transport.take_recorded().len(), 2);
}
