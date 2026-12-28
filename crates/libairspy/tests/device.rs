//! Device-gated integration tests — the M6 hardware-validation suite.
//!
//! Rate-table and capture checks also run in CI with synthetic inputs.
//! Only tests that talk to a real Airspy over USB are `#[ignore]`d.
//! With an Airspy connected, run them single-threaded — the tests
//! share one physical device and each opens it exclusively:
//!
//! ```sh
//! cargo test -p libairspy-rs --test device -- --ignored --test-threads=1
//! ```
//!
//! The bias tee is deliberately never enabled: these tests cannot
//! know what is attached to the antenna port, and 4.5 V on the wrong
//! hardware is destructive.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use libairspy_rs::commands::{BoardId, SampleType};
use libairspy_rs::reader::SampleBlock;
use libairspy_rs::{Device, RxStopReason, list_devices};

#[path = "device/samplerates.rs"]
mod samplerates;
#[path = "support/stall.rs"]
mod stall;
#[path = "device/sustained.rs"]
mod sustained;
use stall::with_stall_guard;

/// A tuning target for the streaming tests. The content of the
/// spectrum does not matter (no antenna may be attached); 100 MHz is
/// simply a valid, mid-band frequency.
const TEST_FREQ_HZ: u32 = 100_000_000;

/// Blocks to pull for the short per-type streams — enough to cross
/// several USB transfers without dragging the suite out.
const SHORT_STREAM_BLOCKS: usize = 5;

/// Retunes during one stream, each this far above the last. Twenty
/// steps of 1 MHz from [`TEST_FREQ_HZ`] end at 120 MHz, inside the
/// 24 MHz to 1.75 GHz that `airspy.h` documents.
const RETUNES: u32 = 20;
const RETUNE_STEP_HZ: u32 = 1_000_000;

/// Blocks to pull after each retune, so the stream has to go on.
const BLOCKS_PER_CHANNEL: usize = 2;

/// Stops timed at each sample rate, for each way of stopping.
const TIMED_STOPS: usize = 20;

/// Long enough for the slowest rate to fill an iterator's channel of
/// eight blocks: 2.5 MSPS delivers a block every 26 ms.
const BACKLOG_TIME: Duration = Duration::from_millis(300);

/// The longest that one stop may take. An R2 takes 1 to 2 ms. The
/// reader waits up to 500 ms for a USB completion, and a stop must not
/// sit that out (#246).
const STOP_LIMIT: Duration = Duration::from_millis(100);

/// The longest that the first block of a new stream may take. The
/// slowest rate delivers a block every 26 ms.
const FIRST_BLOCK_LIMIT: Duration = Duration::from_secs(2);

/// `airspy_set_lna_gain`'s clamp bound (`value > 14` in
/// `airspyone_host` `libairspy/src/airspy.c`).
const LNA_GAIN_MAX: u8 = 14;
/// `airspy_set_mixer_gain`'s clamp bound (`value > 15` in
/// `airspy.c`).
const MIXER_GAIN_MAX: u8 = 15;
/// `airspy_set_vga_gain`'s clamp bound (`value > 15` in `airspy.c`).
const VGA_GAIN_MAX: u8 = 15;
/// The last index of `airspy.c`'s 22-entry
/// `airspy_linearity_*_gains` / `airspy_sensitivity_*_gains` tables.
const COMPOSITE_GAIN_MAX: u8 = 21;

/// One past the largest 12-bit ADC value — the sample width of
/// `airspy.c`'s `unpack_samples` bitstream. Unpacked RAW words stay
/// below this (top nibble of every 16-bit word zero); the packed
/// 12-bit stream uses every nibble.
const ADC_WORD_LIMIT: u16 = 1 << 12;

/// Pull a handful of transfers in the device's current configuration,
/// asserting each reports the expected latched sample type.
fn capture_blocks(
    device: Device,
    expected_type: SampleType,
    count: usize,
) -> (Device, Vec<SampleBlock>) {
    with_stall_guard(device, move |device| {
        let mut blocks = Vec::new();
        {
            let iter = device.rx_blocks().expect("rx_blocks");
            for transfer in iter.take(count) {
                assert_eq!(
                    transfer.sample_type, expected_type,
                    "transfer reports the wrong sample type"
                );
                blocks.push(transfer.samples);
            }
        }
        assert!(!device.is_streaming(), "stream still live after drop");
        blocks
    })
}

/// One way of stopping RX, returning how long the stop took.
type TimedStop = fn(&mut Device) -> Duration;

/// Pull one block, let the stream back up behind the iterator and return
/// how long dropping it takes. The consumer is then blocked on a full
/// channel, and its exit is what wakes the reader.
fn timed_iterator_stop(device: &mut Device) -> Duration {
    let mut blocks = device.rx_blocks().expect("rx_blocks");
    blocks.next().expect("first block");
    std::thread::sleep(BACKLOG_TIME);
    let started = Instant::now();
    drop(blocks);
    started.elapsed()
}

/// Start RX, wait for the first block and return how long the stop takes.
fn timed_stop(device: &mut Device) -> Duration {
    let (tx, first_block) = mpsc::sync_channel(1);
    device
        .start_rx(move |_| {
            let _ = tx.try_send(());
            true
        })
        .expect("start");
    first_block
        .recv_timeout(FIRST_BLOCK_LIMIT)
        .expect("first block");
    let started = Instant::now();
    device.stop_rx().expect("stop");
    started.elapsed()
}

/// Fraction of 16-bit words in a RAW block whose top nibble is used.
fn high_nibble_ratio(bytes: &[u8]) -> f64 {
    let (words, _) = bytes.as_chunks::<2>();
    let high = words
        .iter()
        .filter(|w| u16::from_le_bytes(**w) >= ADC_WORD_LIMIT)
        .count();
    #[allow(clippy::cast_precision_loss)]
    let ratio = high as f64 / words.len().max(1) as f64;
    ratio
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SERIAL_NUMBER_UNUSED` in `airspyone_host`'s `airspy.c` — serial 0
    /// is the "no filter" sentinel `airspy_open_sn` treats as "open the
    /// first device", so a real device's serial must never read as 0.
    const SERIAL_NUMBER_UNUSED: u64 = 0;

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn enumerates_at_least_one_device() {
        let serials = list_devices().expect("list_devices");
        assert!(!serials.is_empty(), "no Airspy enumerated");
        for serial in &serials {
            println!("enumerated serial: 0x{serial:016X}");
        }
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn discovered_serial_round_trips_through_open_serial() {
        // Exercises the serial string-descriptor path end to end (issue
        // #75, finding #1): a failed descriptor read or parse would
        // silently drop the device from list_devices AND make open_serial
        // return NotFound. Compare the reopened board's own identity too.
        // A shared decoder bug could otherwise pass both USB checks.
        let serials = list_devices().expect("list_devices");
        assert!(!serials.is_empty(), "no Airspy enumerated");
        for serial in serials {
            assert_ne!(
                serial, SERIAL_NUMBER_UNUSED,
                "serial descriptor read/parsed as zero"
            );
            println!("reopening discovered serial: 0x{serial:016X}");
            let device = Device::open_serial(serial)
                .expect("open_serial with a serial that discovery just read");
            let [_, _, high, low] = device.partid_serialno().expect("board identity").serial_no;
            assert_eq!(serial, (u64::from(high) << 32) | u64::from(low));
            drop(device);
        }
    }

    #[test]
    #[ignore = "requires exactly one idle Airspy"]
    fn verified_open_matches_usb_and_board_identity() {
        let (device, serial) = Device::open_verified(None).expect("single verified radio");
        let [_, _, high, low] = device.partid_serialno().expect("board identity").serial_no;
        assert_ne!(serial, 0);
        assert_eq!(format!("{serial:016X}"), format!("{high:08X}{low:08X}"));
        drop(device);
        let (_device, selected) = Device::open_verified(Some(serial)).expect("explicit serial");
        assert_eq!(selected, serial);
    }

    #[test]
    #[ignore = "requires exactly one idle Airspy"]
    fn a_radio_held_by_another_handle_reports_in_use() {
        use libairspy_rs::{Error, ErrorKind, SelectionError};

        // A second handle stands in for another program. The operating
        // system refuses its claim, and the error must name the radio.
        let (held, serial) = Device::open_verified(None).expect("single verified radio");
        let refused = Device::open_verified(Some(serial))
            .map(|(_, serial)| serial)
            .expect_err("a held radio cannot be claimed again");
        let cause = match &refused {
            SelectionError::Claim {
                serial: named,
                error,
            } if *named == serial => Some(error),
            _ => None,
        };
        assert!(matches!(cause, Some(Error::Usb(_))), "{refused:?}");
        // The cause is "in use", which is not a conflict inside one
        // handle. The unverified opens report the same cause. nusb 0.2.10
        // reports a held WinUSB device as its kind "other" (issue #263).
        if cfg!(not(windows)) {
            let kinds = [
                cause.map(Error::kind),
                Device::open_serial(serial).err().as_ref().map(Error::kind),
                Device::open().err().as_ref().map(Error::kind),
            ];
            assert_eq!(kinds, [Some(ErrorKind::InUse); 3]);
        }
        drop(held);
        let (_device, reopened) = Device::open_verified(Some(serial)).expect("released radio");
        assert_eq!(reopened, serial);
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn open_with_unknown_serial_reports_not_found() {
        let serials = list_devices().expect("list_devices");
        assert!(!serials.is_empty(), "no Airspy enumerated");
        // Zero selects the first device, so use a missing nonzero serial.
        let unknown = (1..=u64::MAX)
            .find(|serial| !serials.contains(serial))
            .expect("a serial absent from the attached devices");
        assert!(matches!(
            Device::open_serial(unknown),
            Err(libairspy_rs::Error::NotFound)
        ));
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn identity_reads_match_an_airspy() {
        let device = Device::open().expect("open");
        let board_id = device.board_id().expect("board_id");
        println!("board id: {board_id}");
        assert_eq!(
            BoardId::from_u8(board_id),
            Some(BoardId::ProtoAirspy),
            "unexpected board id {board_id}"
        );

        let version = device.version_string().expect("version_string");
        println!("firmware: {version}");
        assert_ne!(version, "");
        assert!(version.contains("AirSpy"), "unexpected version: {version}");

        let ids = device.partid_serialno().expect("partid_serialno");
        println!(
            "part id: 0x{:08X} 0x{:08X}, serial: 0x{:08X}{:08X}",
            ids.part_id[0], ids.part_id[1], ids.serial_no[2], ids.serial_no[3]
        );
        assert_ne!(ids.serial_no, [0; 4], "serial reads as all zero");
    }

    #[test]
    #[ignore = "requires Airspy hardware with firmware-reported sample rates"]
    fn samplerate_table_is_populated() -> Result<(), String> {
        let mut device = Device::open().expect("open");
        device.set_sample_type(SampleType::Int16Iq).expect("IQ");
        let iq = device.try_samplerates().expect("IQ rate discovery");
        let inferred = device.samplerates_inferred();
        let firmware = device.version_string().expect("firmware version");
        device.set_sample_type(SampleType::Int16Real).expect("real");
        let real = device.try_samplerates().expect("real rates");
        println!("{firmware}, IQ Hz {iq:?}, real Hz {real:?}, inferred {inferred}");
        samplerates::validate(&firmware, inferred, &iq, &real)
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn control_surface_accepts_the_full_range() {
        let mut device = Device::open().expect("open");
        device.set_samplerate(0).expect("set_samplerate index 0");
        device.set_freq(TEST_FREQ_HZ).expect("set_freq");

        // Gain endpoints (clamping covered by unit tests; here the wire
        // must accept the extremes).
        device.set_lna_gain(0).expect("lna 0");
        device.set_lna_gain(LNA_GAIN_MAX).expect("lna max");
        device.set_mixer_gain(0).expect("mixer 0");
        device.set_mixer_gain(MIXER_GAIN_MAX).expect("mixer max");
        device.set_vga_gain(0).expect("vga 0");
        device.set_vga_gain(VGA_GAIN_MAX).expect("vga max");
        device.set_linearity_gain(0).expect("linearity 0");
        device
            .set_linearity_gain(COMPOSITE_GAIN_MAX)
            .expect("linearity max");
        device.set_sensitivity_gain(0).expect("sensitivity 0");
        device
            .set_sensitivity_gain(COMPOSITE_GAIN_MAX)
            .expect("sensitivity max");
        device.set_lna_agc(false).expect("lna agc off");
        device.set_mixer_agc(false).expect("mixer agc off");
        device.set_packing(false).expect("packing off");
        // NOTE: set_rf_bias(true) is intentionally absent — see the
        // module docs. Turning it off is safe regardless.
        device.set_rf_bias(false).expect("bias off");
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn streams_every_sample_type() {
        let mut device = Device::open().expect("open");
        device.set_samplerate(0).expect("rate");
        device.set_freq(TEST_FREQ_HZ).expect("freq");

        for sample_type in [
            SampleType::Float32Iq,
            SampleType::Float32Real,
            SampleType::Int16Iq,
            SampleType::Int16Real,
            SampleType::Uint16Real,
            SampleType::Raw,
        ] {
            device.set_sample_type(sample_type).expect("set type");
            let (returned, blocks) = capture_blocks(device, sample_type, SHORT_STREAM_BLOCKS);
            device = returned;
            assert_eq!(blocks.len(), SHORT_STREAM_BLOCKS, "{sample_type:?}");
            for block in &blocks {
                // Each sample type must arrive in its own block
                // variant — the conversion dispatch, not just the
                // latched metadata.
                let (len, finite) = match (sample_type, block) {
                    (SampleType::Float32Iq | SampleType::Float32Real, SampleBlock::Float32(s)) => {
                        (s.len(), s.iter().all(|v| v.is_finite()))
                    }
                    (SampleType::Int16Iq | SampleType::Int16Real, SampleBlock::Int16(s)) => {
                        (s.len(), true)
                    }
                    (SampleType::Uint16Real, SampleBlock::Uint16(s)) => (s.len(), true),
                    (SampleType::Raw, SampleBlock::Raw(s)) => (s.len(), true),
                    (_, other) => {
                        unreachable!("{sample_type:?} delivered the wrong variant: {other:?}")
                    }
                };
                assert!(len > 0, "{sample_type:?}: empty block");
                assert!(finite, "{sample_type:?}: non-finite samples");
            }
            println!("{sample_type:?}: {} blocks OK", blocks.len());
        }
    }

    /// Check both the delivered block size and the ADC bit layout in each mode.
    #[test]
    #[ignore = "requires Airspy hardware"]
    fn packed_raw_capture_streams() {
        // airspy.c: airspy_set_packing selects device->buffer_size in bytes.
        const UNPACKED_BYTES: usize = 262_144;
        const PACKED_BYTES: usize = 6144 * 24;

        let mut device = Device::open().expect("open");
        device.set_samplerate(0).expect("rate");
        device.set_freq(TEST_FREQ_HZ).expect("freq");
        device.set_sample_type(SampleType::Raw).expect("type");

        // Unpacked RAW: 12-bit ADC values in 16-bit words — every word
        // below ADC_WORD_LIMIT, top nibbles all zero.
        device.set_packing(false).expect("packing off");
        let (returned, unpacked) = capture_blocks(device, SampleType::Raw, SHORT_STREAM_BLOCKS);
        device = returned;
        assert_eq!(unpacked.len(), SHORT_STREAM_BLOCKS);
        for block in &unpacked {
            let SampleBlock::Raw(bytes) = block else {
                unreachable!("expected raw block, got {block:?}");
            };
            assert_eq!(bytes.len(), UNPACKED_BYTES);
            assert!(
                high_nibble_ratio(bytes) == 0.0,
                "unpacked RAW words exceed 12 bits"
            );
        }

        // Packed RAW: a continuous 12-bit stream uses every nibble, so a
        // substantial share of word-aligned reads land above the 12-bit
        // limit — this is what proves set_packing(true) took effect on
        // the wire.
        device.set_packing(true).expect("packing on");
        let (returned, packed) = capture_blocks(device, SampleType::Raw, SHORT_STREAM_BLOCKS);
        device = returned;
        assert_eq!(packed.len(), SHORT_STREAM_BLOCKS);
        for block in &packed {
            let SampleBlock::Raw(bytes) = block else {
                unreachable!("expected raw block, got {block:?}");
            };
            assert_eq!(bytes.len(), PACKED_BYTES);
            assert!(
                high_nibble_ratio(bytes) > 0.05,
                "packed RAW stream looks unpacked (top nibbles unused)"
            );
        }
        device.set_packing(false).expect("packing off again");
    }

    /// The R2 retains packing across handle close. A new session must
    /// decode ordinary ADC words without an explicit `set_packing` call.
    #[test]
    #[ignore = "requires Airspy hardware"]
    fn reopen_after_packed_capture_restores_unpacked_raw() {
        let serial = *list_devices().expect("list").first().expect("Airspy");
        let mut device = Device::open_serial(serial).expect("open");
        device.set_sample_type(SampleType::Raw).expect("type");
        device.set_samplerate(0).expect("rate");
        device.set_packing(true).expect("packing on");
        let (device, packed) = capture_blocks(device, SampleType::Raw, SHORT_STREAM_BLOCKS);
        drop(device);

        let mut device = Device::open_serial(serial).expect("reopen");
        device.set_sample_type(SampleType::Raw).expect("type");
        device.set_samplerate(0).expect("rate");
        let (mut device, reopened) = capture_blocks(device, SampleType::Raw, SHORT_STREAM_BLOCKS);
        device
            .set_packing(false)
            .expect("restore packing after test");

        assert_eq!(packed.len(), SHORT_STREAM_BLOCKS);
        assert_eq!(reopened.len(), SHORT_STREAM_BLOCKS);
        for block in &packed {
            let SampleBlock::Raw(bytes) = block else {
                unreachable!("expected RAW")
            };
            assert!(high_nibble_ratio(bytes) > 0.05, "expected packed ADC data");
        }
        for block in &reopened {
            let SampleBlock::Raw(bytes) = block else {
                unreachable!("expected RAW")
            };
            assert!(
                high_nibble_ratio(bytes) == 0.0,
                "reopened RAW words exceed 12 bits"
            );
        }
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn sustained_capture_has_no_drops() -> Result<(), String> {
        let mut device = Device::open().expect("open");
        device
            .set_sample_type(SampleType::Int16Iq)
            .expect("int16 iq");
        let nominal = device.select_samplerate(0).expect("rate at index 0");
        device.set_freq(TEST_FREQ_HZ).expect("freq");

        let (device, result) = with_stall_guard(device, move |device| {
            let iter = device.rx_blocks().expect("rx_blocks");
            sustained::measure(iter, nominal, Instant::now)
        });
        let capture = result
            .map_err(|error| format!("{error}, RX termination: {:?}", device.rx_termination()))?;
        println!(
            "sustained: {} IQ frames in {:.3}s = {:.3} MSPS (nominal {:.1}), dropped {}",
            capture.frames,
            capture.elapsed.as_secs_f64(),
            capture.rate_hz() / 1e6,
            f64::from(nominal) / 1e6,
            capture.dropped
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn retunes_through_the_iterator_lose_no_samples() {
        let mut device = Device::open().expect("open");
        device
            .set_sample_type(SampleType::Int16Iq)
            .expect("int16 iq");
        device.select_samplerate(0).expect("rate at index 0");
        device.set_freq(TEST_FREQ_HZ).expect("freq");

        let (device, received) = with_stall_guard(device, |device| {
            let mut blocks = device.rx_blocks().expect("rx_blocks");
            let mut received = 0;
            for step in 1..=RETUNES {
                blocks
                    .device()
                    .set_freq(TEST_FREQ_HZ + step * RETUNE_STEP_HZ)
                    .expect("retune");
                received += blocks.by_ref().take(BLOCKS_PER_CHANNEL).count();
            }
            received
        });
        assert_eq!(received, RETUNES as usize * BLOCKS_PER_CHANNEL);
        let report = device.rx_termination().expect("report");
        assert_eq!(report.reason, RxStopReason::Requested);
        assert_eq!(report.dropped_samples, Some(0));
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn stop_rx_does_not_sit_out_the_readers_wait() {
        let mut device = Device::open().expect("open");
        device
            .set_sample_type(SampleType::Int16Iq)
            .expect("int16 iq");
        device.set_freq(TEST_FREQ_HZ).expect("freq");
        let rates = device.samplerates();
        assert!(!rates.is_empty(), "no sample rates");

        let (device, timed) = with_stall_guard(device, move |device| {
            let ways: [(&str, TimedStop); 2] = [
                ("stop_rx", timed_stop),
                ("iterator drop", timed_iterator_stop),
            ];
            let mut timed = Vec::new();
            for rate in rates {
                device.select_samplerate(rate).expect("rate");
                for (way, stop) in ways {
                    let mut stops: Vec<_> = (0..TIMED_STOPS).map(|_| stop(device)).collect();
                    stops.sort_unstable();
                    timed.push((rate, way, stops));
                }
            }
            timed
        });
        for (rate, way, stops) in timed {
            let (fastest, median, slowest) =
                (stops[0], stops[TIMED_STOPS / 2], stops[TIMED_STOPS - 1]);
            println!("{rate} Hz, {way}: {fastest:?} to {slowest:?}, median {median:?}");
            assert!(slowest < STOP_LIMIT, "{way} at {rate} Hz took {slowest:?}");
        }
        let report = device.rx_termination().expect("report");
        assert_eq!(report.reason, RxStopReason::Requested);
    }

    #[test]
    #[ignore = "requires Airspy hardware"]
    fn stream_restarts_cleanly() {
        let mut device = Device::open().expect("open");
        device.set_samplerate(0).expect("rate");
        device.set_freq(TEST_FREQ_HZ).expect("freq");
        device.set_sample_type(SampleType::Float32Iq).expect("type");
        for round in 0..3 {
            let (returned, blocks) = capture_blocks(device, SampleType::Float32Iq, 2);
            device = returned;
            assert_eq!(blocks.len(), 2, "round {round}");
        }
    }
}
