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

/// How often a stream that sends plain frames measures LZ4 again: its data may change.
pub const SAMPLE_EVERY: u32 = 32;

/// How much of a frame a stream that sends plain frames compresses to measure LZ4: enough to time, a small part of
/// a frame of 256 KB–1 MB, so that measuring costs about 1% of encoding (all of a 1 MB frame cost 8%).
pub const SAMPLE_BYTES: usize = 64 << 10;

/// How much more data per second LZ4 must carry to be chosen: below it, measurement noise would flip the choice.
pub const MARGIN: f64 = 1.1;

/// Samples smaller than this are not measured: their time is mostly fixed cost.
pub const MIN_SAMPLE_BYTES: usize = 16 << 10;

/// The weight of a new measurement in the running ratio and speed.
const WEIGHT: f64 = 0.25;

/// What one stream (one producer thread's frames for one partition) knows and chose. For each frame: when
/// [`Self::needs_sample`], LZ4 of part of the frame goes to [`Self::measure`]; the frame is stored as [`Self::next`]
/// says; a compressed frame is measured too, and [`Self::sent`] counts the frame.
#[derive(Debug, Clone)]
pub struct CompressionChoice {
    policy: StreamCompression,
    /// the running ratio of plain to compressed bytes, and LZ4's speed in plain bytes per second; `None` before the
    /// first measurement
    measured: Option<(f64, f64)>,
    /// frames sent since the last measurement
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

    /// Whether the stream should measure LZ4 on part of the next frame before it chooses: it knows nothing yet, or it
    /// has sent [`SAMPLE_EVERY`] plain frames since it last measured (compressed frames measure themselves).
    pub fn needs_sample(&self) -> bool {
        matches!(self.policy, StreamCompression::Adaptive { .. })
            && (self.measured.is_none() || self.since_sample >= SAMPLE_EVERY)
    }

    /// How to store the next frame.
    pub fn next(&self) -> Compression {
        match self.policy {
            StreamCompression::None => Compression::None,
            StreamCompression::Lz4 => Compression::Lz4,
            StreamCompression::Adaptive { .. } => self.chosen,
        }
    }

    /// LZ4 made `stored` bytes of `plain` in `elapsed`: the running ratio and speed take it in, and the stream
    /// chooses again. Too small a sample tells little and is left out.
    pub fn measure(&mut self, plain: usize, stored: usize, elapsed: Duration) {
        let StreamCompression::Adaptive { link_bytes_per_second } = self.policy else {
            return;
        };
        if plain < MIN_SAMPLE_BYTES || stored == 0 {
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

    /// A frame went, stored with `used`.
    pub fn sent(&mut self, used: Compression) {
        if used == Compression::None {
            self.since_sample = self.since_sample.saturating_add(1);
        }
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

    /// what LZ4 took for `bytes`, at `speed` bytes per second
    fn took(bytes: usize, speed: f64) -> Duration {
        Duration::from_secs_f64(bytes as f64 / speed)
    }

    fn adaptive(gbit: f64) -> CompressionChoice {
        CompressionChoice::new(StreamCompression::Adaptive {
            link_bytes_per_second: gigabits(gbit),
        })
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
        let mut slow = adaptive(1.0);
        // it knows nothing yet: it measures part of the first frame before it chooses
        assert!(slow.needs_sample());
        slow.measure(SAMPLE_BYTES, SAMPLE_BYTES * 2 / 5, took(SAMPLE_BYTES, 0.8e9));
        assert!(!slow.needs_sample());
        assert_eq!(slow.next(), Compression::Lz4);
        let (ratio, _) = slow.measured().unwrap();
        assert!((ratio - 2.5).abs() < 1e-3, "{ratio}");
        // compressed frames measure themselves: it never samples
        for _ in 0..100 {
            slow.measure(FRAME, FRAME * 2 / 5, took(FRAME, 0.8e9));
            slow.sent(Compression::Lz4);
            assert!(!slow.needs_sample());
        }

        let mut fast = adaptive(100.0);
        fast.measure(SAMPLE_BYTES, SAMPLE_BYTES * 2 / 5, took(SAMPLE_BYTES, 0.8e9));
        // plain frames, then a sample again after SAMPLE_EVERY of them
        for _ in 0..SAMPLE_EVERY {
            assert!(!fast.needs_sample());
            assert_eq!(fast.next(), Compression::None);
            fast.sent(Compression::None);
        }
        assert!(fast.needs_sample());

        // the data changes: frames that no longer compress turn a slow stream back to plain frames
        for _ in 0..20 {
            slow.measure(FRAME, FRAME, took(FRAME, 0.8e9));
        }
        assert_eq!(slow.next(), Compression::None);
    }

    /// The machine may stop a stream while it measures, so that LZ4 looks far slower than it is.
    #[test]
    fn one_slow_measurement_costs_a_stream_few_compressed_frames() {
        let pause = Duration::from_millis(500);
        // among others it takes a quarter off the speed at most: 0.6 GB/s is still far more than the link needs
        let mut stream = adaptive(1.0);
        stream.measure(SAMPLE_BYTES, SAMPLE_BYTES * 2 / 5, took(SAMPLE_BYTES, 0.8e9));
        stream.measure(FRAME, FRAME * 2 / 5, pause);
        assert_eq!(stream.next(), Compression::Lz4);

        // the first one decides alone: plain frames, until the next sample
        let mut stream = adaptive(1.0);
        stream.measure(SAMPLE_BYTES, SAMPLE_BYTES * 2 / 5, pause);
        for _ in 0..SAMPLE_EVERY {
            assert!(!stream.needs_sample());
            assert_eq!(stream.next(), Compression::None);
            stream.sent(Compression::None);
        }
        assert!(stream.needs_sample());
        stream.measure(SAMPLE_BYTES, SAMPLE_BYTES * 2 / 5, took(SAMPLE_BYTES, 0.8e9));
        assert_eq!(stream.next(), Compression::Lz4);
    }

    #[test]
    fn small_samples_and_fixed_policies_measure_nothing() {
        let mut stream = adaptive(1.0);
        // the last, small frame of a stream tells little: still nothing measured, and plain until it knows
        stream.measure(1_000, 400, Duration::from_micros(1));
        assert!(stream.measured().is_none());
        assert!(stream.needs_sample());
        assert_eq!(stream.next(), Compression::None);

        for (policy, always) in [
            (StreamCompression::None, Compression::None),
            (StreamCompression::Lz4, Compression::Lz4),
        ] {
            let mut stream = CompressionChoice::new(policy);
            assert!(!stream.needs_sample());
            stream.measure(FRAME, FRAME / 3, took(FRAME, 0.8e9));
            stream.sent(always);
            assert_eq!(stream.next(), always);
            assert!(stream.measured().is_none());
        }
    }
}
