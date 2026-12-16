//! Whether a stream compresses its frames (`docs/DISTRIBUTED.md` §5.4): LZ4 pays only when the link, not the core
//! that compresses, is what limits the stream, and only for data that compresses well. A stream measures both on its
//! own frames and decides as it goes; a local stream never compresses.

use super::Compression;
use std::time::Duration;

/// How a transport wants the frames of its streams stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCompression {
    /// never compressed: a stream within a machine, where the copy is the cost
    None,
    /// always LZ4
    Lz4,
    /// LZ4 when it carries more data per second over a link of this many bytes per second than plain frames do,
    /// by what the stream measured of its own frames
    Adaptive { link_bytes_per_second: u64 },
}

/// The link speeds of §5.4's sweep, in bytes per second.
pub fn gigabits(gbit: f64) -> u64 {
    (gbit * 1e9 / 8.0) as u64
}

/// How often a stream that sends plain frames compresses one to measure again: its data may change.
pub const SAMPLE_EVERY: u32 = 32;

/// How much more data per second LZ4 must carry to be chosen: below it, measurement noise would flip the choice.
pub const MARGIN: f64 = 1.1;

/// Frames smaller than this are not measured: their time is mostly fixed cost.
const MIN_SAMPLE_BYTES: usize = 16 << 10;

/// The weight of a new measurement in the running ratio and speed.
const WEIGHT: f64 = 0.25;

/// What one stream (one producer thread's frames for one partition) knows and chose.
#[derive(Debug, Clone)]
pub struct CompressionChoice {
    policy: StreamCompression,
    /// the running ratio of plain to compressed bytes, and LZ4's speed in plain bytes per second; `None` before the
    /// first measurement
    measured: Option<(f64, f64)>,
    /// plain frames sent since the last measurement
    since_sample: u32,
    /// what the measurements chose
    chosen: Compression,
}

impl CompressionChoice {
    pub fn new(policy: StreamCompression) -> Self {
        Self {
            policy,
            measured: None,
            since_sample: 0,
            chosen: Compression::None,
        }
    }

    /// How to store the next frame: LZ4 to measure when the stream knows nothing yet or has not measured for
    /// [`SAMPLE_EVERY`] frames, otherwise what the measurements chose.
    pub fn next(&self) -> Compression {
        match self.policy {
            StreamCompression::None => Compression::None,
            StreamCompression::Lz4 => Compression::Lz4,
            StreamCompression::Adaptive { .. } => {
                if self.measured.is_none() || self.since_sample >= SAMPLE_EVERY {
                    Compression::Lz4
                } else {
                    self.chosen
                }
            }
        }
    }

    /// A frame went: `plain` bytes before compression, `stored` after, stored with `used`, which took `elapsed`.
    pub fn sent(&mut self, used: Compression, plain: usize, stored: usize, elapsed: Duration) {
        let StreamCompression::Adaptive { link_bytes_per_second } = self.policy else {
            return;
        };
        if used == Compression::None || plain < MIN_SAMPLE_BYTES || stored == 0 {
            self.since_sample = self.since_sample.saturating_add(1);
            return;
        }
        let ratio = plain as f64 / stored as f64;
        let speed = plain as f64 / elapsed.as_secs_f64().max(1e-9);
        let (ratio, speed) = match self.measured {
            None => (ratio, speed),
            Some((r, s)) => (r + WEIGHT * (ratio - r), s + WEIGHT * (speed - s)),
        };
        self.measured = Some((ratio, speed));
        self.since_sample = 0;
        self.chosen = choose(link_bytes_per_second as f64, ratio, speed);
    }

    /// The ratio and LZ4 speed measured so far.
    pub fn measured(&self) -> Option<(f64, f64)> {
        self.measured
    }
}

/// LZ4 or not for a link of `link` bytes per second, data that compresses `ratio` times, and LZ4 that compresses
/// `speed` plain bytes per second on one core: plain frames carry `link` bytes of data per second (encoding them is
/// several times faster, 3 GB/s in the benchmark of §14), LZ4 frames as much as the core compresses or `ratio` times
/// the link, whichever is less. Decompressing is faster than compressing, so the reader doesn't lower that.
pub fn choose(link: f64, ratio: f64, speed: f64) -> Compression {
    let lz4 = speed.min(link * ratio);
    if lz4 > link * MARGIN {
        Compression::Lz4
    } else {
        Compression::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = 256 << 10;

    /// what LZ4 took for a frame of [`FRAME`] bytes, at `speed` bytes per second
    fn took(speed: f64) -> Duration {
        Duration::from_secs_f64(FRAME as f64 / speed)
    }

    #[test]
    fn lz4_pays_on_a_slow_link_for_data_that_compresses() {
        // the benchmark's lineitem: 2.5 times smaller, LZ4 at 0.8 GB/s on a core
        assert_eq!(choose(gigabits(1.0) as f64, 2.5, 0.8e9), Compression::Lz4);
        // at 10 Gbit and above the core is the limit: 0.8 GB/s against 1.25
        assert_eq!(choose(gigabits(10.0) as f64, 2.5, 0.8e9), Compression::None);
        assert_eq!(choose(gigabits(100.0) as f64, 2.5, 0.8e9), Compression::None);
        // data that hardly compresses doesn't pay even on a slow link
        assert_eq!(choose(gigabits(1.0) as f64, 1.05, 0.8e9), Compression::None);
    }

    #[test]
    fn a_stream_measures_chooses_and_measures_again() {
        let mut slow = CompressionChoice::new(StreamCompression::Adaptive {
            link_bytes_per_second: gigabits(1.0),
        });
        // it knows nothing yet: the first frame is compressed, to measure
        assert_eq!(slow.next(), Compression::Lz4);
        slow.sent(Compression::Lz4, FRAME, FRAME * 2 / 5, took(0.8e9));
        assert_eq!(slow.next(), Compression::Lz4);
        let (ratio, _) = slow.measured().unwrap();
        assert!((ratio - 2.5).abs() < 1e-4, "{ratio}");

        let mut fast = CompressionChoice::new(StreamCompression::Adaptive {
            link_bytes_per_second: gigabits(100.0),
        });
        assert_eq!(fast.next(), Compression::Lz4);
        fast.sent(Compression::Lz4, FRAME, FRAME * 2 / 5, took(0.8e9));
        // plain frames, then one compressed again after SAMPLE_EVERY of them
        for _ in 0..SAMPLE_EVERY {
            assert_eq!(fast.next(), Compression::None);
            fast.sent(Compression::None, FRAME, FRAME, Duration::from_micros(20));
        }
        assert_eq!(fast.next(), Compression::Lz4);

        // the data changes: frames that no longer compress turn a slow stream back to plain frames
        for _ in 0..20 {
            slow.sent(Compression::Lz4, FRAME, FRAME, took(0.8e9));
        }
        assert_eq!(slow.next(), Compression::None);
    }

    #[test]
    fn small_frames_and_fixed_policies_measure_nothing() {
        let mut stream = CompressionChoice::new(StreamCompression::Adaptive {
            link_bytes_per_second: gigabits(1.0),
        });
        // the last, small frame of a stream tells little: still nothing measured
        stream.sent(Compression::Lz4, 1_000, 400, Duration::from_micros(1));
        assert!(stream.measured().is_none());
        assert_eq!(stream.next(), Compression::Lz4);

        for (policy, always) in [
            (StreamCompression::None, Compression::None),
            (StreamCompression::Lz4, Compression::Lz4),
        ] {
            let mut stream = CompressionChoice::new(policy);
            stream.sent(always, FRAME, FRAME / 3, took(0.8e9));
            assert_eq!(stream.next(), always);
            assert!(stream.measured().is_none());
        }
    }
}
