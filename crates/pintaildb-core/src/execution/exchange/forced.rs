//! Forced exchanges, a test mode (`docs/DISTRIBUTED.md` §9): with `PINTAILDB_FORCE_EXCHANGE=N` in the environment,
//! the distributed planner's pass (`optimizer/distribute.rs`) splits every operator it can into `N` partitions, and
//! the fragments run over the in-memory transport (`plan.rs`). Results must not change: the corpus run in this mode
//! checks the exchange path on real plans. Here: how the frames of those exchanges are encoded, and how much they
//! hold.

use super::FrameEncoding;
use super::compression::{StreamCompression, gigabits};
use std::sync::OnceLock;

pub use crate::optimizer::distribute::{
    FORCE_EXCHANGE_VARIABLE, FORCE_JOIN_VARIABLE, JoinStrategy, forced_join_strategy, forced_partitions,
    with_forced_join_strategy, with_forced_partitions,
};

/// What a forced exchange holds before its producer pauses: small, so that the corpus exercises backpressure, but
/// not so small that pausing dominates: at 64 KiB a join of 100 million rows (pg_lateral.test) took 20 times as long
/// as without exchanges, as the producer's workers paused and resumed every few morsels.
pub const FORCED_BYTE_CAP: usize = 1 << 20;

/// The frames of forced exchanges: encoded, as between machines, so that the corpus exercises the chunk codec on the
/// vectors of real plans. Smaller than the 256 KB of a real transport, so that the corpus's small tables still fill
/// several frames. `PINTAILDB_FORCE_EXCHANGE_LZ4=1` compresses them all; `PINTAILDB_FORCE_EXCHANGE_LINK=G` lets each
/// stream choose, as for a link of `G` Gbit/s ([`StreamCompression::Adaptive`]).
pub(super) fn forced_encoding() -> FrameEncoding {
    static COMPRESSION: OnceLock<StreamCompression> = OnceLock::new();
    let compression = *COMPRESSION.get_or_init(|| {
        let link = std::env::var("PINTAILDB_FORCE_EXCHANGE_LINK")
            .ok()
            .and_then(|gbit| gbit.trim().parse::<f64>().ok())
            .filter(|gbit| *gbit > 0.0);
        match link {
            Some(gbit) => StreamCompression::Adaptive {
                link_bytes_per_second: gigabits(gbit),
            },
            None if std::env::var("PINTAILDB_FORCE_EXCHANGE_LZ4").is_ok_and(|v| v == "1") => StreamCompression::Lz4,
            None => StreamCompression::None,
        }
    });
    FrameEncoding {
        target_bytes: 64 << 10,
        compression,
    }
}
