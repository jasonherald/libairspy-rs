//! Measure sustained delivery independently of receiver startup and shutdown.

use std::time::{Duration, Instant};

use libairspy_rs::commands::SampleType;
use libairspy_rs::reader::{OwnedTransfer, SampleBlock};

const INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
pub(super) struct Capture {
    pub frames: u64,
    pub elapsed: Duration,
    pub dropped: u64,
}

impl Capture {
    // Even a full run up to the stall timeout stays well below 2^53 frames.
    #[allow(clippy::cast_precision_loss)]
    pub fn rate_hz(&self) -> f64 {
        self.frames as f64 / self.elapsed.as_secs_f64()
    }
}

fn iq_frames(block: &OwnedTransfer) -> Result<u64, String> {
    let (SampleType::Int16Iq, SampleBlock::Int16(samples)) = (block.sample_type, &block.samples)
    else {
        return Err("expected an Int16 IQ block".into());
    };
    if samples.is_empty() || !samples.len().is_multiple_of(2) {
        return Err(format!("invalid IQ block with {} samples", samples.len()));
    }
    Ok((samples.len() / 2) as u64)
}

pub(super) fn measure(
    mut blocks: impl Iterator<Item = OwnedTransfer>,
    nominal_hz: u32,
    mut now: impl FnMut() -> Instant,
) -> Result<Capture, String> {
    let first = blocks
        .next()
        .ok_or("premature EOF before the first IQ block")?;
    let start = now();
    // Start at the first delivery. Check its format and drops, but only
    // subsequent frames have a corresponding inter-block interval.
    iq_frames(&first)?;
    let mut capture = Capture {
        dropped: first.dropped_samples,
        ..Capture::default()
    };
    drop(first);

    while capture.elapsed < INTERVAL {
        let Some(block) = blocks.next() else {
            return Err(format!(
                "premature EOF: last IQ block at {:?} of {INTERVAL:?}, {} frames, {} dropped",
                capture.elapsed, capture.frames, capture.dropped
            ));
        };
        capture.elapsed = now().duration_since(start);
        capture.frames += iq_frames(&block)?;
        capture.dropped += block.dropped_samples;
    }

    if capture.dropped != 0 {
        return Err(format!(
            "dropped {} samples during sustained capture",
            capture.dropped
        ));
    }
    let rate = capture.rate_hz();
    if rate <= f64::from(nominal_hz) * 0.9 {
        return Err(format!(
            "throughput {rate} too far below nominal {nominal_hz}"
        ));
    }
    Ok(capture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    // Small, exact frame counts keep the boundary cases easy to verify.
    const NOMINAL_HZ: u32 = 100;

    fn iq(frames: usize) -> OwnedTransfer {
        OwnedTransfer {
            samples: SampleBlock::Int16(vec![0; frames * 2]),
            sample_type: SampleType::Int16Iq,
            dropped_samples: 0,
        }
    }

    fn run(deliveries: impl IntoIterator<Item = (u64, OwnedTransfer)>) -> Result<Capture, String> {
        let start = Instant::now();
        let clock = Cell::new(start);
        let blocks = deliveries.into_iter().map(|(millis, block)| {
            clock.set(start + Duration::from_millis(millis));
            block
        });
        measure(blocks, NOMINAL_HZ, || clock.get())
    }

    #[test]
    fn one_second_at_nominal_rate_is_premature_eof() {
        let error = run([(0, iq(100)), (1000, iq(100))]).expect_err("short run");
        assert!(
            error.contains("premature EOF: last IQ block at 1s of 3s"),
            "{error}"
        );
    }

    #[test]
    fn disconnect_and_slow_cleanup_cannot_extend_the_last_delivery() {
        let start = Instant::now();
        let clock = Cell::new(start);
        let mut deliveries = [(0, iq(100)), (2900, iq(290))].into_iter();
        let blocks = std::iter::from_fn(|| {
            let next = deliveries.next();
            // The receiver takes another 250 ms to return EOF.
            let millis = next.as_ref().map_or(3150, |(at, _)| *at);
            clock.set(start + Duration::from_millis(millis));
            next.map(|(_, block)| block)
        });
        let error = measure(blocks, NOMINAL_HZ, || clock.get()).expect_err("disconnect");
        assert!(clock.get().duration_since(start) > INTERVAL);
        assert!(
            error.contains("premature EOF: last IQ block at 2.9s"),
            "{error}"
        );
    }

    #[test]
    fn no_data_or_an_empty_final_block_cannot_complete_a_run() {
        let error = run([]).expect_err("no blocks");
        assert!(error.contains("premature EOF before the first IQ block"));
        for blocks in [[(0, iq(0)), (3000, iq(300))], [(0, iq(1)), (3000, iq(0))]] {
            assert!(run(blocks).expect_err("empty block").contains("0 samples"));
        }
    }

    #[test]
    fn only_complete_int16_iq_frames_advance_the_measurement() {
        let mut real = iq(100);
        real.sample_type = SampleType::Int16Real;
        let mut wrong_storage = iq(100);
        wrong_storage.samples = SampleBlock::Uint16(vec![0; 200]);
        for block in [real, wrong_storage] {
            let error = run([(0, iq(1)), (2900, iq(290)), (3000, block)]).expect_err("format");
            assert!(error.contains("expected an Int16 IQ block"));
        }
        let mut partial = iq(1);
        partial.samples = SampleBlock::Int16(vec![1, 2, 3]);
        let error = run([(0, iq(1)), (2900, iq(290)), (3000, partial)]).expect_err("partial frame");
        assert!(error.contains("3 samples"));
    }

    #[test]
    fn first_block_cannot_inflate_a_slow_rate() {
        // Exactly 90% still fails. A late final block extends the denominator.
        for (millis, frames) in [(3000, 270), (4000, 300)] {
            let error = run([(0, iq(100)), (millis, iq(frames))]).expect_err("slow stream");
            assert!(error.contains("throughput"), "{error}");
        }
    }

    #[test]
    fn drops_on_either_boundary_fail_the_capture() {
        for index in [0, 1] {
            let mut blocks = [(0, iq(100)), (3000, iq(300))];
            blocks[index].1.dropped_samples = 4;
            assert!(
                run(blocks)
                    .expect_err("drops")
                    .contains("dropped 4 samples")
            );
        }
    }

    #[test]
    fn complete_interval_counts_only_frames_after_the_first_delivery() {
        let blocks = [
            (5000, iq(100)),
            (6000, iq(100)),
            (8000, iq(200)),
            (8001, iq(0)),
        ];
        let capture = run(blocks).expect("three seconds after startup");
        assert_eq!(capture.elapsed, INTERVAL);
        assert_eq!(capture.frames, 300);
        assert_eq!(capture.dropped, 0);
    }

    #[test]
    fn first_delivery_past_the_deadline_counts_in_full() {
        let capture = run([(0, iq(1)), (2999, iq(270)), (3010, iq(1))]).expect("above 90%");
        assert_eq!(capture.elapsed, Duration::from_millis(3010));
        assert_eq!(capture.frames, 271);
    }
}
