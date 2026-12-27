//! A flash request has to outlast an erase that is still running.
//!
//! The firmware starts a 64 KiB erase and answers at once. The next flash
//! request of any kind is answered when the chip is ready again (#235).

use super::*;
use crate::ErrorKind;
use std::time::Duration;

/// The slowest 64 KiB erase in the datasheets of the two chips that the
/// firmware accepts: `tSE` of the S25FL032P. `tBE2` of the W25Q80BV is 1 s.
const SLOWEST_ERASE: Duration = Duration::from_secs(2);

type FlashRequest = fn(&Device) -> Result<()>;

/// One request of each kind, as it follows an erase.
const REQUESTS: [(&str, FlashRequest); 4] = [
    ("erase", |device| device.spiflash_erase()),
    ("sector erase", |device| device.spiflash_erase_sector(2)),
    ("write", |device| device.spiflash_write(0, &[0xA5; PAGE])),
    ("read", |device| device.spiflash_read(0, &mut [0; PAGE])),
];

/// Erase, then send `request` to a radio that answers it after `latency`.
fn after_an_erase(request: FlashRequest, latency: Duration) -> Result<()> {
    let (transport, device) = idle_device();
    transport.script_reads(vec![Ok(vec![0xFF; PAGE])]);
    transport.script_latencies(vec![Duration::ZERO, latency]);
    device
        .spiflash_erase()
        .expect("the erase is answered at once");
    let result = request(&device);
    // The driver sends each request once: a second write could land
    // behind a first one that the radio completes late.
    assert_eq!(transport.take_recorded().len(), 2);
    result
}

#[test]
fn every_flash_request_outlasts_twice_the_slowest_erase() {
    for (name, request) in REQUESTS {
        let result = after_an_erase(request, 2 * SLOWEST_ERASE);
        assert!(result.is_ok(), "{name} after an erase: {result:?}");
    }
}

#[test]
fn a_flash_request_waits_no_longer_than_its_timeout() {
    for (name, request) in REQUESTS {
        let result = after_an_erase(request, wire::FLASH_TIMEOUT);
        assert!(result.is_ok(), "{name} answered at the limit: {result:?}");
        let late = wire::FLASH_TIMEOUT + Duration::from_millis(1);
        let error = after_an_erase(request, late).expect_err(name);
        assert!(matches!(error, Error::Transfer(TransferError::Cancelled)));
    }
}

#[test]
fn a_flash_request_that_gets_no_answer_fails_as_timed_out() {
    for (name, request) in REQUESTS {
        let error = after_an_erase(request, Duration::MAX).expect_err(name);
        assert!(matches!(error, Error::Transfer(TransferError::Cancelled)));
        assert_eq!(error.kind(), ErrorKind::TimedOut, "{name}");
    }
}

#[test]
fn requests_outside_flash_keep_the_timeout_of_the_c_library() {
    // LIBUSB_CTRL_TIMEOUT_MS in airspy.c.
    let limit = Duration::from_millis(500);
    let (transport, device) = idle_device();
    transport.script_latencies(vec![limit, limit + Duration::from_millis(1)]);
    device.set_freq(100_000_000).expect("answered at the limit");
    let error = device.set_freq(100_000_000).expect_err("answered late");
    assert!(matches!(error, Error::Transfer(TransferError::Cancelled)));
}
