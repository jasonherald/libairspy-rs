//! Vendor-request plumbing — the typed control-transfer layer every
//! device feature builds on, mirroring the `libusb_control_transfer`
//! call pattern used throughout `airspy.c`.
//!
//! Construct the nusb requests here, before dispatch to either transport.
//! The control requests in `airspy.c` use vendor type and device recipient.
//! The request type (`ControlIn` or `ControlOut`) fixes direction.
//! Reads return the copied byte count for command-specific length checks.
//! Writes must transfer exactly the requested payload, including empty
//! receiver-mode and register writes.

use core::time::Duration;

use nusb::transfer::{ControlIn, ControlOut, ControlType, Recipient};

use crate::commands::Command;
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transport::UsbTransport;

/// `LIBUSB_CTRL_TIMEOUT_MS` (500) in airspy.c.
const CTRL_TIMEOUT: Duration = Duration::from_millis(500);

/// The time allowed for one SPI flash request.
///
/// Deviation from C, which allows a flash request the same 500 ms as any
/// other. The [firmware] starts a 64 KiB erase and answers at once. It
/// answers the next flash request, whichever it is, only when the chip is
/// ready again: `w25q80bv_setup` repeats the device ID instruction, which
/// the chip ignores during an erase, and the erase, program and read
/// routines wait while the status register reports busy. So that request
/// has to outlast the erase.
///
/// The firmware accepts two chips. A 64 KiB erase takes the W25Q80BV up
/// to 1 s (`tBE2`) and the S25FL032P up to 2 s (`tSE`). Five seconds is
/// 2.5 times the slower maximum. A request that times out here leaves an
/// erased sector unprogrammed. The margin costs nothing but a later report
/// of a radio that has stopped answering.
///
/// [firmware]: https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/w25q80bv.c
const FLASH_TIMEOUT: Duration = Duration::from_secs(5);

/// The time the host allows `command` before it gives up. The match has
/// no fallback arm, so a new command cannot get a timeout by default.
const fn timeout(command: Command) -> Duration {
    match command {
        Command::SpiflashErase
        | Command::SpiflashWrite
        | Command::SpiflashRead
        | Command::SpiflashEraseSector => FLASH_TIMEOUT,
        Command::Invalid
        | Command::ReceiverMode
        | Command::Si5351cWrite
        | Command::Si5351cRead
        | Command::R820tWrite
        | Command::R820tRead
        | Command::BoardIdRead
        | Command::VersionStringRead
        | Command::BoardPartIdSerialNoRead
        | Command::SetSamplerate
        | Command::SetFreq
        | Command::SetLnaGain
        | Command::SetMixerGain
        | Command::SetVgaGain
        | Command::SetLnaAgc
        | Command::SetMixerAgc
        | Command::MsVendorCmd
        | Command::SetRfBias
        | Command::GpioWrite
        | Command::GpioRead
        | Command::GpiodirWrite
        | Command::GpiodirRead
        | Command::GetSamplerates
        | Command::SetPacking => CTRL_TIMEOUT,
    }
}

/// Zero `wValue` for requests that carry no value parameter — the
/// literal `0` wValue argument in e.g. `airspy_set_freq`'s
/// `libusb_control_transfer` call (airspy.c).
pub(crate) const NO_WVALUE: u16 = 0;
/// Zero `wIndex` for requests that carry no index parameter — the
/// literal `0` wIndex argument in the same C calls.
pub(crate) const NO_WINDEX: u16 = 0;

/// Also used during discovery, before a validated `Device` exists.
pub(crate) fn vendor_in(
    handle: &dyn UsbTransport,
    command: Command,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> Result<usize> {
    let request = ControlIn {
        control_type: ControlType::Vendor,
        recipient: Recipient::Device,
        request: command as u8,
        value,
        index,
        length: u16::try_from(data.len()).map_err(|_| Error::InvalidParam)?,
    };
    let reply = handle.read_control(request, timeout(command))?;
    let count = reply.len().min(data.len());
    data[..count].copy_from_slice(&reply[..count]);
    Ok(count)
}

/// Shared by device setters and the stream's receiver-mode commands.
pub(crate) fn vendor_out(
    handle: &dyn UsbTransport,
    command: Command,
    value: u16,
    index: u16,
    data: &[u8],
) -> Result<()> {
    // nusb derives the 16-bit wLength from the slice when encoding SETUP.
    u16::try_from(data.len()).map_err(|_| Error::InvalidParam)?;
    let request = ControlOut {
        control_type: ControlType::Vendor,
        recipient: Recipient::Device,
        request: command as u8,
        value,
        index,
        data,
    };
    let actual = handle.write_control(request, timeout(command))?;
    if actual != data.len() {
        return Err(Error::TransferLengthMismatch {
            expected: data.len(),
            actual,
        });
    }
    Ok(())
}

impl Device {
    /// Device-to-host vendor request. Returns the number of bytes
    /// transferred into `data`.
    pub(crate) fn vendor_in(
        &self,
        command: Command,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> Result<usize> {
        vendor_in(self.usb_handle(), command, value, index, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::mock::{ControlCall, MockTransport, WriteCompletion, wire};

    #[test]
    fn typed_requests_match_the_c_flash_transfers() {
        // Distinct address halves expose swapped wValue/wIndex. The requested
        // length must be recorded even when the reply is short.
        let usb = MockTransport::default();
        usb.script_reads(vec![Ok(vec![7, 8])]);
        usb.script_writes(vec![Ok(WriteCompletion::Full)]);
        let mut buf = [0xAA; 4];
        let n = vendor_in(&usb, Command::SpiflashRead, 0x01, 0x2345, &mut buf).expect("IN");
        assert_eq!(n, 2);
        assert_eq!(buf, [7, 8, 0xAA, 0xAA]);
        vendor_out(&usb, Command::SpiflashWrite, 0x0A, 0xBCDE, &[1, 2, 3]).expect("OUT");
        assert_eq!(
            usb.take_recorded(),
            [
                ControlCall {
                    request_type: wire::VENDOR_IN,
                    request: wire::SPIFLASH_READ,
                    value: 0x01,
                    index: 0x2345,
                    data: vec![0; 4],
                    timeout: wire::FLASH_TIMEOUT,
                },
                ControlCall {
                    request_type: wire::VENDOR_OUT,
                    request: wire::SPIFLASH_WRITE,
                    value: 0x0A,
                    index: 0xBCDE,
                    data: vec![1, 2, 3],
                    timeout: wire::FLASH_TIMEOUT,
                },
            ]
        );
    }

    #[test]
    fn even_an_oversized_mock_reply_cannot_overrun_the_read_buffer() {
        let usb = MockTransport::default();
        usb.script_reads(vec![Ok(vec![1, 2, 3])]);
        let mut buf = [0; 2];
        let n = vendor_in(&usb, Command::SpiflashRead, 0, 0, &mut buf).expect("IN");
        assert_eq!(n, 2);
        assert_eq!(buf, [1, 2]);
    }

    #[test]
    fn maximum_usb_length_is_preserved_in_both_directions() {
        // Exercise wLength directly, outside command-specific limits.
        let usb = MockTransport::default();
        usb.script_reads(vec![Ok(vec![])]);
        let length = usize::from(u16::MAX);
        let mut buf = vec![0; length];
        let n = vendor_in(&usb, Command::SpiflashRead, 0, 0, &mut buf).expect("IN");
        assert_eq!(n, 0);
        vendor_out(&usb, Command::SpiflashWrite, 0, 0, &buf).expect("OUT");
        let calls = usb.take_recorded();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].data.len(), length);
        assert_eq!(calls[1].data.len(), length);
    }

    #[test]
    fn unrepresentable_control_lengths_fail_before_dispatch() {
        // Directly exercise the USB limit. Public operations have smaller,
        // command-specific limits (at most one flash page, for example).
        let usb = MockTransport::default();
        let mut buf = vec![0; usize::from(u16::MAX) + 1];
        assert!(matches!(
            vendor_in(&usb, Command::SpiflashRead, 0, 0, &mut buf),
            Err(Error::InvalidParam)
        ));
        assert!(matches!(
            vendor_out(&usb, Command::SpiflashWrite, 0, 0, &buf),
            Err(Error::InvalidParam)
        ));
        assert_eq!(usb.take_recorded(), []);
    }
}
