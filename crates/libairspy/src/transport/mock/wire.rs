//! C-defined wire expectations for boundary tests — transcribed
//! independently from the Rust enums (`commands.rs`) so a
//! Rust-to-wire mismatch cannot hide. Sources: the
//! `airspy_vendor_request` enum (`airspy_commands.h`), the
//! `receiver_mode_t` enum, `LIBUSB_CTRL_TIMEOUT_MS` (airspy.c),
//! and the vendor `bmRequestType` compositions.

use std::time::Duration;

/// `AIRSPY_RECEIVER_MODE = 1` (`airspy_commands.h`).
pub(crate) const RECEIVER_MODE: u8 = 1;
/// `RECEIVER_MODE_OFF = 0` (`airspy_commands.h`).
pub(crate) const RECEIVER_MODE_OFF: u16 = 0;
/// `RECEIVER_MODE_RX = 1` (`airspy_commands.h`).
pub(crate) const RECEIVER_MODE_RX: u16 = 1;
/// `AIRSPY_SET_FREQ = 13` (`airspy_commands.h`).
pub(crate) const SET_FREQ: u8 = 13;
/// `AIRSPY_BOARD_ID_READ = 9` (`airspy_commands.h`).
pub(crate) const BOARD_ID_READ: u8 = 9;
/// `AIRSPY_VERSION_STRING_READ` (`airspy_commands.h`).
pub(crate) const VERSION_STRING_READ: u8 = 10;
/// `AIRSPY_BOARD_PARTID_SERIALNO_READ` (`airspy_commands.h`).
pub(crate) const BOARD_PARTID_SERIALNO_READ: u8 = 11;
/// One byte in `airspy_board_id_read` (airspy.c).
pub(crate) const BOARD_ID_BYTES: usize = 1;
/// `VERSION_LOCAL_SIZE - 1` in `airspy_version_string_read` (airspy.c).
pub(crate) const VERSION_BYTES: usize = 127;
/// `sizeof(airspy_read_partid_serialno_t)` in `airspy_board_partid_serialno_read` (airspy.c).
pub(crate) const PARTID_SERIALNO_BYTES: usize = 24;
/// `AIRSPY_GET_SAMPLERATES = 25` (`airspy_commands.h`).
pub(crate) const GET_SAMPLERATES: u8 = 25;
/// `AIRSPY_SET_SAMPLERATE = 12` (`airspy_commands.h`).
pub(crate) const SET_SAMPLERATE: u8 = 12;
/// `AIRSPY_SET_LNA_GAIN = 14` (`airspy_commands.h`).
pub(crate) const SET_LNA_GAIN: u8 = 14;
/// `AIRSPY_SET_MIXER_GAIN = 15` (`airspy_commands.h`).
pub(crate) const SET_MIXER_GAIN: u8 = 15;
/// `AIRSPY_SET_VGA_GAIN = 16` (`airspy_commands.h`).
pub(crate) const SET_VGA_GAIN: u8 = 16;
/// `AIRSPY_SET_LNA_AGC = 17` (`airspy_commands.h`).
pub(crate) const SET_LNA_AGC: u8 = 17;
/// `AIRSPY_SET_MIXER_AGC = 18` (`airspy_commands.h`).
pub(crate) const SET_MIXER_AGC: u8 = 18;
/// `AIRSPY_GPIO_WRITE = 21` (`airspy_commands.h`).
pub(crate) const GPIO_WRITE: u8 = 21;
/// `AIRSPY_SET_PACKING = 26` (`airspy_commands.h`).
pub(crate) const SET_PACKING: u8 = 26;
/// `AIRSPY_SI5351C_WRITE = 2` (`airspy_commands.h`).
pub(crate) const SI5351C_WRITE: u8 = 2;
/// `AIRSPY_SI5351C_READ = 3` (`airspy_commands.h`).
pub(crate) const SI5351C_READ: u8 = 3;
/// `AIRSPY_R820T_WRITE = 4` (`airspy_commands.h`).
pub(crate) const R820T_WRITE: u8 = 4;
/// `AIRSPY_R820T_READ = 5` (`airspy_commands.h`).
pub(crate) const R820T_READ: u8 = 5;
/// `AIRSPY_SPIFLASH_ERASE = 6` (`airspy_commands.h`).
pub(crate) const SPIFLASH_ERASE: u8 = 6;
/// `AIRSPY_SPIFLASH_WRITE = 7` (`airspy_commands.h`).
pub(crate) const SPIFLASH_WRITE: u8 = 7;
/// `AIRSPY_SPIFLASH_READ = 8` (`airspy_commands.h`).
pub(crate) const SPIFLASH_READ: u8 = 8;
/// `AIRSPY_GPIO_READ = 22` (`airspy_commands.h`).
pub(crate) const GPIO_READ: u8 = 22;
/// `AIRSPY_GPIODIR_WRITE = 23` (`airspy_commands.h`).
pub(crate) const GPIODIR_WRITE: u8 = 23;
/// `AIRSPY_GPIODIR_READ = 24` (`airspy_commands.h`).
pub(crate) const GPIODIR_READ: u8 = 24;
/// `AIRSPY_SPIFLASH_ERASE_SECTOR = 27` (`airspy_commands.h`).
pub(crate) const SPIFLASH_ERASE_SECTOR: u8 = 27;
/// OUT|VENDOR|DEVICE (airspy.c's host-to-device transfers).
pub(crate) const VENDOR_OUT: u8 = 0x40;
/// IN|VENDOR|DEVICE (airspy.c's device-to-host transfers).
pub(crate) const VENDOR_IN: u8 = 0xC0;
/// `LIBUSB_CTRL_TIMEOUT_MS = 500` (airspy.c).
pub(crate) const CTRL_TIMEOUT: Duration = Duration::from_millis(500);
/// The four flash requests wait longer than C does (#235).
pub(crate) const FLASH_TIMEOUT: Duration = Duration::from_secs(5);
/// R2 IQ table, also the fixed rc3 indices in `airspy_commands.h`.
pub(crate) const R2_SAMPLERATES: [u32; 2] = [10_000_000, 2_500_000];
/// Test-only sentinel recorded by the mock's `clear_halt` so its
/// ordering relative to the receiver-mode control calls is
/// observable. Not a real vendor request (0xFE is unused by
/// `airspy_commands.h`).
pub(crate) const CLEAR_HALT_MARKER: u8 = 0xFE;
