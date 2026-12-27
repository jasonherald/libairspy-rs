//! Decode the USB string shared by discovery and verified selection.

/// USB 2.0, Table 9-5, STRING.
pub(super) const STRING_DESCRIPTOR: u8 = 0x03;

/// `SERIAL_AIRSPY_EXPECTED_SIZE` in airspy.c, in UTF-16 code units.
/// Firmware rc3 through rc10-6 uses the same prefix and 16 hex digits.
/// <https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/airspy_m0/usb_descriptor.c#L189-L259>
const SERIAL_LEN: usize = 26;

pub(super) fn parse(descriptor: &[u8]) -> Option<u64> {
    // A string decoder can ignore a trailing half code unit.
    // Validate the entire wire reply before accepting any identity.
    let [length, STRING_DESCRIPTOR, data @ ..] = descriptor else {
        return None;
    };
    if usize::from(*length) != descriptor.len() || data.len() != 2 * SERIAL_LEN {
        return None;
    }
    let mut ascii = [0; SERIAL_LEN];
    for (byte, &[low, high]) in ascii.iter_mut().zip(data.as_chunks::<2>().0) {
        if high != 0 || !low.is_ascii() {
            return None;
        }
        *byte = low;
    }
    parse_text(str::from_utf8(&ascii).ok()?)
}

/// Apply the same rules to a serial that is already text, such as the
/// one the operating system reads when it enumerates the radio.
pub(super) fn parse_text(text: &str) -> Option<u64> {
    let digits = text.strip_prefix("AIRSPY SN:")?;
    // from_str_radix accepts a leading '+', which cannot identify a board.
    if text.len() != SERIAL_LEN || !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return None;
    }
    super::serial_filter(u64::from_str_radix(digits, 16).ok()?)
}

#[cfg(test)]
pub(super) fn usb_string(text: &str) -> Vec<u8> {
    let mut raw = vec![0, 0x03];
    raw.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    raw[0] = u8::try_from(raw.len()).expect("USB string fixture fits one descriptor");
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_serials_use_the_entire_64_bit_field() {
        for (text, expected) in [
            ("AIRSPY SN:0123456789ABCDEF", 0x0123_4567_89ab_cdef),
            ("AIRSPY SN:00000000644064dc", 0x6440_64dc),
            ("AIRSPY SN:fFfFfFfFfFfFfFfF", u64::MAX),
            ("AIRSPY SN:0000000000000001", 1),
        ] {
            assert_eq!(parse(&usb_string(text)), Some(expected), "{text}");
            assert_eq!(parse_text(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn only_complete_nonzero_airspy_serials_are_identities() {
        for text in [
            "",
            "AIRSPY SN:0000000000000000",
            "AIRSPY SN:0123456789ABCDE",
            "AIRSPY SN:0123456789ABCDEF0",
            "AIRSPY SN:0123456789ABCDEF\0",
            "AIRSPY SN:0123456789ABCDEF-extra",
            "XXXXXXXXXX0123456789ABCDEF",
            "AirSpy SN:0123456789ABCDEF",
            "AIRSPY SN:+123456789ABCDEF",
            "AIRSPY SN:-123456789ABCDEF",
            "AIRSPY SN: 123456789ABCDEF",
            "AIRSPY SN:0x123456789ABCDE",
            "AIRSPY SN:12ZZZZZZZZZZZZZZ",
            "AIRSPY SN:0123456789ABCDE\0",
            "AIRSPY SNé0123456789ABCDEF",
            "AIRSPY SN:0123456789ABCDEé",
            // U+0131 has the same low byte as ASCII '1'.
            "AIRSPY SN:0123456789ABCDEı",
        ] {
            assert_eq!(parse(&usb_string(text)), None, "{text:?}");
            assert_eq!(parse_text(text), None, "{text:?}");
        }
    }

    #[test]
    fn invalid_usb_framing_cannot_hide_extra_bytes() {
        let mut raw = usb_string("AIRSPY SN:0123456789ABCDEF");
        assert_eq!(raw.len(), 54);
        for end in 0..raw.len() {
            assert_eq!(parse(&raw[..end]), None);
        }
        raw[1] = 0x02;
        assert_eq!(parse(&raw), None);
        raw[1] = 0x03;
        raw[0] = 52;
        assert_eq!(parse(&raw), None);
        raw[0] = 54;
        raw.push(0);
        assert_eq!(parse(&raw), None);
        raw[0] = 55;
        assert_eq!(parse(&raw), None);
    }
}
