//! Board information reads, ported from `airspy_board_id_read`,
//! `airspy_version_string_read`, and
//! `airspy_board_partid_serialno_read` in `airspy.c`.

use crate::commands::Command;
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transfer::vendor_in;
use crate::transport::UsbTransport;

/// `VERSION_LOCAL_SIZE` in `airspy_version_string_read` — the wire
/// read requests `VERSION_LOCAL_SIZE - 1` bytes.
const VERSION_LOCAL_SIZE: usize = 128;

/// Words in `airspy_read_partid_serialno_t` (airspy.h): `part_id[2]`
/// followed by `serial_no[4]`.
const PARTID_SERIALNO_WORDS: usize = 6;
/// Wire width of each word (`uint32_t`).
const WORD_LEN: usize = core::mem::size_of::<u32>();
/// `sizeof(airspy_read_partid_serialno_t)` — the transfer length in
/// `airspy_board_partid_serialno_read` (airspy.c).
const PARTID_SERIALNO_LEN: usize = PARTID_SERIALNO_WORDS * WORD_LEN;

/// MCU part id and serial number
/// (`airspy_read_partid_serialno_t` in `airspy.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartIdSerial {
    /// `part_id[2]`
    pub part_id: [u32; 2],
    /// `serial_no[4]`
    pub serial_no: [u32; 4],
}

impl PartIdSerial {
    /// Decode the 24-byte wire representation: `part_id[0..2]` then
    /// `serial_no[0..4]`, each a little-endian `u32` (C applies
    /// `TO_LE` to every word).
    fn from_le_bytes(raw: &[u8; PARTID_SERIALNO_LEN]) -> Self {
        // Panic-free, zero-allocation decode: peel one word-sized
        // chunk per word. The `if let` always matches (the array holds
        // exactly PARTID_SERIALNO_WORDS words) but keeps every path
        // non-panicking per the library rules.
        let mut words = [0u32; PARTID_SERIALNO_WORDS];
        let mut rest: &[u8] = raw;
        for word in &mut words {
            if let Some((chunk, tail)) = rest.split_first_chunk::<WORD_LEN>() {
                *word = u32::from_le_bytes(*chunk);
                rest = tail;
            }
        }
        Self {
            part_id: [words[0], words[1]],
            serial_no: [words[2], words[3], words[4], words[5]],
        }
    }
}

/// What a C caller sees in the version buffer: bytes up to the first
/// NUL, lossily decoded (the firmware string is ASCII in practice).
fn parse_version(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn read_version<'a>(
    handle: &dyn UsbTransport,
    raw: &'a mut [u8; VERSION_LOCAL_SIZE - 1],
) -> Result<&'a [u8]> {
    let n = vendor_in(handle, Command::VersionStringRead, 0, 0, raw)?;
    Ok(&raw[..n])
}

/// rc3 through rc5 send `sizeof(version_string)`, including the final
/// NUL. Require that byte in the transfer before trusting a release tag.
/// Otherwise a short read of a development build could end at the tag.
/// <https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc3/airspy_m0/airspy_m0.c#L76-L77>
pub(crate) fn legacy_version_matches(
    handle: &dyn UsbTransport,
    matches: impl FnOnce(&str) -> bool,
) -> Result<bool> {
    let mut raw = [0; VERSION_LOCAL_SIZE - 1];
    let bytes = read_version(handle, &mut raw)?;
    let Some(text) = bytes.strip_suffix(&[0]) else {
        return Ok(false);
    };
    Ok(text
        .iter()
        .all(|&byte| byte.is_ascii_graphic() || byte == b' ')
        && std::str::from_utf8(text).is_ok_and(matches))
}

impl Device {
    /// Read the raw board id byte (`airspy_board_id_read`). Interpret
    /// it with [`crate::commands::BoardId::from_u8`].
    /// An empty reply returns [`Error::TransferLengthMismatch`].
    pub fn board_id(&self) -> Result<u8> {
        let mut value = [0u8; 1];
        let n = self.vendor_in(Command::BoardIdRead, 0, 0, &mut value)?;
        if n < value.len() {
            // C: result < 1 → AIRSPY_ERROR_LIBUSB.
            return Err(Error::TransferLengthMismatch {
                expected: value.len(),
                actual: n,
            });
        }
        Ok(value[0])
    }

    /// Read the firmware version string (`airspy_version_string_read`).
    ///
    /// Requests up to 127 bytes and displays the bytes before the first
    /// NUL, or the whole reply if unterminated. Invalid UTF-8 is replaced
    /// with the Unicode replacement character. A successful zero-byte
    /// reply or a leading NUL yields an empty string. USB failures return
    /// [`Error::Transfer`].
    ///
    /// Legacy rate and packing detection require a complete, recognized
    /// release string including its terminating NUL.
    pub fn version_string(&self) -> Result<String> {
        let mut raw = [0; VERSION_LOCAL_SIZE - 1];
        Ok(parse_version(read_version(self.usb_handle(), &mut raw)?))
    }

    /// Read the MCU part id and serial number
    /// (`airspy_board_partid_serialno_read`).
    /// Replies shorter than 24 bytes return [`Error::TransferLengthMismatch`].
    pub fn partid_serialno(&self) -> Result<PartIdSerial> {
        let mut raw = [0u8; PARTID_SERIALNO_LEN];
        let n = self.vendor_in(Command::BoardPartIdSerialNoRead, 0, 0, &mut raw)?;
        if n < PARTID_SERIALNO_LEN {
            // C: result < length → AIRSPY_ERROR_LIBUSB.
            return Err(Error::TransferLengthMismatch {
                expected: PARTID_SERIALNO_LEN,
                actual: n,
            });
        }
        Ok(PartIdSerial::from_le_bytes(&raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransferError;
    use crate::control::tests::mock_device;
    use crate::transport::mock::{ControlCall, MockTransport, wire};

    // Two part words and four serial words in airspy_read_partid_serialno_t.
    // Use literal wire bytes so the expected values don't share the decoder.
    const IDENTITY: [u8; wire::PARTID_SERIALNO_BYTES] = [
        0x78, 0x56, 0x34, 0x12, 0xf0, 0xde, 0xbc, 0x9a, // part_id
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, // serial_no[0..2]
        0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, // serial_no[2..4]
    ];

    #[track_caller]
    fn assert_read(transport: &MockTransport, request: u8, bytes: usize) {
        assert_eq!(
            transport.take_recorded(),
            [ControlCall {
                request_type: wire::VENDOR_IN,
                request,
                value: 0,
                index: 0,
                data: vec![0; bytes],
                timeout: wire::CTRL_TIMEOUT,
            }]
        );
    }

    #[test]
    fn board_id_returns_the_raw_byte_and_rejects_an_empty_reply() {
        let (transport, device) = mock_device();
        for id in [0, 0x42] {
            transport.script_reads(vec![Ok(vec![id])]);
            assert_eq!(device.board_id().expect("board id"), id);
            assert_read(&transport, wire::BOARD_ID_READ, wire::BOARD_ID_BYTES);
        }
        transport.script_reads(vec![Ok(Vec::new())]);
        assert!(matches!(
            device.board_id(),
            Err(Error::TransferLengthMismatch {
                expected: wire::BOARD_ID_BYTES,
                actual: 0,
            })
        ));
        assert_read(&transport, wire::BOARD_ID_READ, wire::BOARD_ID_BYTES);
    }

    #[test]
    fn version_string_accepts_every_length_without_a_terminator() {
        let (transport, device) = mock_device();
        let full = "x".repeat(wire::VERSION_BYTES);
        for len in 0..=full.len() {
            let reply = &full[..len];
            transport.script_reads(vec![Ok(reply.as_bytes().to_vec())]);
            assert_eq!(
                device.version_string().expect("display"),
                reply,
                "length {len}"
            );
            assert_read(&transport, wire::VERSION_STRING_READ, wire::VERSION_BYTES);
        }
    }

    #[test]
    fn version_string_decodes_lossily_up_to_the_first_nul() {
        let (transport, device) = mock_device();
        for (reply, expected) in [
            (b"\0".as_slice(), ""),
            (b"\0garbage", ""),
            (b"AirSpy NOS v1.0.0-rc10\0\0\0\0", "AirSpy NOS v1.0.0-rc10"),
            (b"A\xffB\0C\xff", "A\u{fffd}B"),
            (b"no nul at all", "no nul at all"),
        ] {
            transport.script_reads(vec![Ok(reply.to_vec())]);
            assert_eq!(
                device.version_string().expect("display"),
                expected,
                "{reply:?}"
            );
            assert_read(&transport, wire::VERSION_STRING_READ, wire::VERSION_BYTES);
        }
    }

    #[test]
    fn partid_serialno_returns_all_six_little_endian_words_in_order() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(IDENTITY.to_vec())]);
        assert_eq!(
            device.partid_serialno().expect("identity"),
            PartIdSerial {
                part_id: [0x1234_5678, 0x9abc_def0],
                serial_no: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            }
        );
        assert_read(
            &transport,
            wire::BOARD_PARTID_SERIALNO_READ,
            wire::PARTID_SERIALNO_BYTES,
        );
    }

    #[test]
    fn partid_serialno_rejects_every_short_reply() {
        let (transport, device) = mock_device();
        for len in 0..IDENTITY.len() {
            transport.script_reads(vec![Ok(IDENTITY[..len].to_vec())]);
            let error = device.partid_serialno().expect_err("incomplete identity");
            assert!(
                matches!(error, Error::TransferLengthMismatch {
                    expected: wire::PARTID_SERIALNO_BYTES, actual,
                } if actual == len),
                "length {len}: {error:?}"
            );
            assert_read(
                &transport,
                wire::BOARD_PARTID_SERIALNO_READ,
                wire::PARTID_SERIALNO_BYTES,
            );
        }
    }

    #[test]
    fn identity_reads_propagate_usb_errors_without_retrying() {
        let (transport, device) = mock_device();
        for error in [
            TransferError::Stall,
            TransferError::Fault,
            TransferError::Disconnected,
        ] {
            transport.script_reads(vec![Err(error); 3]);
            assert!(matches!(device.board_id(), Err(Error::Transfer(e)) if e == error));
            assert_read(&transport, wire::BOARD_ID_READ, wire::BOARD_ID_BYTES);
            assert!(matches!(device.version_string(), Err(Error::Transfer(e)) if e == error));
            assert_read(&transport, wire::VERSION_STRING_READ, wire::VERSION_BYTES);
            assert!(matches!(device.partid_serialno(), Err(Error::Transfer(e)) if e == error));
            assert_read(
                &transport,
                wire::BOARD_PARTID_SERIALNO_READ,
                wire::PARTID_SERIALNO_BYTES,
            );
        }
    }
}
