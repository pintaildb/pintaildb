// Ported from cpp-baseline/third_party/tdigest/t_digest.hpp @ rust-port-baseline
//
//! Merging t-digest (Derrick R. Burns' implementation, as vendored by the C++ baseline), used by
//! `approx_quantile`.
//!
//! The arithmetic is kept in the same order and in `f64` throughout so results match the C++
//! bit for bit. The C++ capacity management (`Grow`, `reserveForProcess`, the arena allocator)
//! only affects allocation, never results, and is not ported.

use std::cmp::Ordering;

/// `kHighWater`: total centroid count at which a multi-digest merge flushes a batch.
const HIGH_WATER: usize = 40000;
/// `pi` in the C++ header (`3.14159265358979323846`), which rounds to exactly this double.
const PI: f64 = std::f64::consts::PI;

/// `std::min(a, b)`: returns `b` only if `b < a`.
#[inline]
fn std_min(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// `std::max(a, b)`: returns `b` only if `a < b`.
#[inline]
fn std_max(a: f64, b: f64) -> f64 {
    if a < b { b } else { a }
}

/// A weighted mean. Port of `pintaildb_tdigest::Centroid`.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Centroid {
    mean: f64,
    weight: f64,
}

impl Centroid {
    /// `Centroid(Value mean, Weight weight)`.
    pub fn new(mean: f64, weight: f64) -> Self {
        Centroid { mean, weight }
    }

    /// `Centroid::mean`.
    #[inline]
    pub fn mean(&self) -> f64 {
        self.mean
    }

    /// `Centroid::weight`.
    #[inline]
    pub fn weight(&self) -> f64 {
        self.weight
    }

    /// `Centroid::add`: folds `c` into this centroid.
    #[inline]
    pub fn add(&mut self, c: &Centroid) {
        if self.weight != 0.0 {
            self.weight += c.weight;
            self.mean += c.weight * (c.mean - self.mean) / self.weight;
        } else {
            self.weight = c.weight;
            self.mean = c.mean;
        }
    }
}

/// `CentroidComparator` as a total order for sorting/merging (`a.mean() < b.mean()`); means are
/// never NaN (`add` rejects NaN), so this is consistent.
#[inline]
fn cmp_mean(a: &Centroid, b: &Centroid) -> Ordering {
    if a.mean < b.mean {
        Ordering::Less
    } else if b.mean < a.mean {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// How many values of weight 1 a digest of compression 100, as `approx_quantile` has it, processes at once: with one
/// more than `maxUnprocessed`, it is dirty.
pub const DIGEST_BLOCK: usize = 801;

/// The end of the centroids a digest is compressed to.
struct Compression<'a> {
    digest: &'a TDigest,
    /// the centroid that values still go into
    last: Centroid,
    /// the weight up to here, and up to where `last` goes
    weight: f64,
    limit: f64,
    total: f64,
}

impl Compression<'_> {
    /// Takes the next centroid.
    #[inline(always)]
    fn take(&mut self, centroid: Centroid, processed: &mut Vec<Centroid>) {
        let weight = self.weight + centroid.weight;
        if weight <= self.limit {
            self.last.add(&centroid);
        } else {
            processed.push(self.last);
            self.limit = self.digest.limit_after(self.weight, self.total);
            self.last = centroid;
        }
        self.weight = weight;
    }

    /// Takes centroids that follow each other. Many go into the last one, each of which waits for the one before, so
    /// they do that in a loop without a call: a call would have the numbers leave the registers.
    #[inline]
    fn take_all<T: Weighted>(&mut self, centroids: &[T], processed: &mut Vec<Centroid>) {
        let mut rest = centroids.iter().map(T::centroid);
        loop {
            let (mut last, mut weight, limit) = (self.last, self.weight, self.limit);
            let next = rest.find(|centroid| {
                let more = weight + centroid.weight;
                let fits = more <= limit;
                if fits {
                    last.add(centroid);
                    weight = more;
                }
                !fits
            });
            (self.last, self.weight) = (last, weight);
            let Some(next) = next else {
                return;
            };
            self.take(next, processed);
        }
    }
}

/// What a digest is compressed with: a centroid, or a value of weight 1.
trait Weighted {
    fn centroid(&self) -> Centroid;
}

impl Weighted for Centroid {
    #[inline]
    fn centroid(&self) -> Centroid {
        *self
    }
}

impl Weighted for f64 {
    #[inline]
    fn centroid(&self) -> Centroid {
        Centroid::new(*self, 1.0)
    }
}

/// Sorts values that are not NaN as a stable sort does. Values that compare equal are the same but for `-0.0` and `0.0`,
/// which stay in the order they came in.
pub fn sort_block(values: &mut [f64]) {
    if values.is_sorted() {
        return;
    }
    let is_negative_zero = |v: &f64| v.to_bits() == (-0.0_f64).to_bits();
    let zeros: Vec<f64> = if values.iter().any(is_negative_zero) {
        values.iter().copied().filter(|&v| v == 0.0).collect()
    } else {
        Vec::new()
    };
    values.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    if !zeros.is_empty() {
        let first = values.partition_point(|&v| v < 0.0);
        values[first..first + zeros.len()].copy_from_slice(&zeros);
    }
}

/// Emulation of `std::priority_queue` (`std::push_heap` / `std::pop_heap`) as implemented by
/// libc++ (LLVM >= 15, the Apple toolchain): sift-up on push, Floyd sift-down on pop that prefers
/// the left child on ties. The order in which equal-priority elements leave the queue is what
/// makes this matter: it decides how equal-mean centroids of different weight are interleaved.
/// libstdc++ breaks child ties towards the right child, so merges of three or more equal-mean
/// lists can differ between C++ standard libraries; with at most two entries (the C++ baseline's only use:
/// merging one digest into another) both libraries behave identically.
struct StdPriorityQueue<T, F: Fn(&T, &T) -> bool> {
    heap: Vec<T>,
    /// The `Compare` of the priority queue: `less(a, b)` means `a` has lower priority.
    less: F,
}

impl<T: Copy, F: Fn(&T, &T) -> bool> StdPriorityQueue<T, F> {
    fn new(less: F) -> Self {
        StdPriorityQueue { heap: Vec::new(), less }
    }

    fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    fn top(&self) -> T {
        self.heap[0]
    }

    /// libc++ `__sift_up` over `heap[..len]`, for the element at `len - 1`.
    fn sift_up(&mut self, len: usize) {
        if len > 1 {
            let mut last = len - 1;
            let mut parent = (len - 2) / 2;
            if (self.less)(&self.heap[parent], &self.heap[last]) {
                let t = self.heap[last];
                loop {
                    self.heap[last] = self.heap[parent];
                    last = parent;
                    if parent == 0 {
                        break;
                    }
                    parent = (parent - 1) / 2;
                    if !(self.less)(&self.heap[parent], &t) {
                        break;
                    }
                }
                self.heap[last] = t;
            }
        }
    }

    /// `priority_queue::push` = `push_back` + `std::push_heap`.
    fn push(&mut self, value: T) {
        self.heap.push(value);
        let len = self.heap.len();
        self.sift_up(len);
    }

    /// `priority_queue::pop` = `std::pop_heap` + `pop_back` (libc++ Floyd variant).
    fn pop(&mut self) {
        let len = self.heap.len();
        if len > 1 {
            let top = self.heap[0];
            // __floyd_sift_down
            let mut hole = 0usize;
            loop {
                let mut child = 2 * hole + 1;
                if child + 1 < len && (self.less)(&self.heap[child], &self.heap[child + 1]) {
                    child += 1;
                }
                self.heap[hole] = self.heap[child];
                hole = child;
                if child > (len - 2) / 2 {
                    break;
                }
            }
            let last = len - 1;
            if hole == last {
                self.heap[hole] = top;
            } else {
                self.heap[hole] = self.heap[last];
                self.heap[last] = top;
                self.sift_up(hole + 1);
            }
        }
        self.heap.pop();
    }
}

/// Port of `pintaildb_tdigest::TDigest`.
#[derive(Clone, Debug)]
pub struct TDigest {
    compression: f64,
    /// Initialized to `std::numeric_limits<double>::max()`.
    min: f64,
    /// Initialized to `std::numeric_limits<double>::lowest()`, so that negative values raise it too.
    max: f64,
    max_processed: usize,
    max_unprocessed: usize,
    processed_weight: f64,
    unprocessed_weight: f64,
    processed: Vec<Centroid>,
    unprocessed: Vec<Centroid>,
    cumulative: Vec<f64>,
}

impl Default for TDigest {
    /// `TDigest(allocator)`: the default compression is 1000.
    fn default() -> Self {
        TDigest::new(1000.0)
    }
}

#[allow(
    dead_code,
    reason = "the whole API of C++'s `TDigest`, of which the quantile functions use a part"
)]
impl TDigest {
    /// `TDigest(allocator, compression)` (the C++ baseline's `approx_quantile` uses compression 100).
    pub fn new(compression: f64) -> Self {
        TDigest::with_sizes(compression, 0, 0)
    }

    /// `TDigest(allocator, compression, unmergedSize, mergedSize)`; a size of 0 picks the default
    /// (`processedSize` / `unprocessedSize`).
    pub fn with_sizes(compression: f64, unmerged_size: usize, merged_size: usize) -> Self {
        TDigest {
            compression,
            min: f64::MAX,
            max: f64::MIN,
            max_processed: Self::processed_size(merged_size, compression),
            max_unprocessed: Self::unprocessed_size(unmerged_size, compression),
            processed_weight: 0.0,
            unprocessed_weight: 0.0,
            processed: Vec::new(),
            unprocessed: Vec::new(),
            cumulative: Vec::new(),
        }
    }

    /// `TDigest(processed, unprocessed, compression, unmergedSize, mergedSize)`: rebuilds a digest
    /// from centroid lists. `processed` must be sorted by mean. Weights are recomputed, `min`/`max`
    /// are taken from the first/last processed centroid (unprocessed centroids do not contribute).
    pub fn from_centroids(
        processed: Vec<Centroid>,
        unprocessed: Vec<Centroid>,
        compression: f64,
        unmerged_size: usize,
        merged_size: usize,
    ) -> Self {
        let mut td = TDigest::with_sizes(compression, unmerged_size, merged_size);
        td.processed = processed;
        td.unprocessed = unprocessed;
        td.processed_weight = Self::weight_of(&td.processed);
        td.unprocessed_weight = Self::weight_of(&td.unprocessed);
        if let (Some(first), Some(last)) = (td.processed.first(), td.processed.last()) {
            td.min = std_min(td.min, first.mean);
            td.max = std_max(td.max, last.mean);
        }
        td.update_cumulative();
        td
    }

    /// Import path used by `ApproxQuantileImportState`: `TDigest(std::move(centroids), {},
    /// compression, 0, 0)` followed by `setMinMax(min, max)`.
    ///
    /// Before 0.3.0, as in the C++ baseline, an empty digest started with the smallest positive number as its `max`, so
    /// saved states without a value above zero have that. For them the mean of the last centroid is the `max`: the
    /// largest value itself if that centroid has only one, else an estimate below it. A state whose largest value really
    /// is that number can't be told apart only where it shares the last centroid with values below zero.
    pub fn from_parts(compression: f64, min: f64, max: f64, centroids: Vec<Centroid>) -> Self {
        let mut td = TDigest::from_centroids(centroids, Vec::new(), compression, 0, 0);
        let max = if max == f64::MIN_POSITIVE && td.max <= 0.0 {
            td.max
        } else {
            max
        };
        td.set_min_max(min, max);
        td
    }

    /// The digest as bytes, for [`Self::from_bytes`]: as it is, with the values it has yet to process, so that the one
    /// read takes more values as this one would.
    pub fn write_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(24 + 16 * self.total_size());
        bytes.extend_from_slice(&(self.processed.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&self.min.to_le_bytes());
        bytes.extend_from_slice(&self.max.to_le_bytes());
        for centroid in self.processed.iter().chain(&self.unprocessed) {
            bytes.extend_from_slice(&centroid.mean.to_le_bytes());
            bytes.extend_from_slice(&centroid.weight.to_le_bytes());
        }
        bytes
    }

    /// The digest [`Self::write_bytes`] gave the bytes of; `None` for other bytes.
    pub fn from_bytes(compression: f64, bytes: &[u8]) -> Option<Self> {
        let (header, centroids) = bytes.split_first_chunk::<24>()?;
        let number = |bytes: &[u8]| f64::from_le_bytes(bytes.try_into().expect("8 bytes"));
        let processed = u64::from_le_bytes(header[..8].try_into().expect("8 bytes")) as usize;
        let (centroids, []) = centroids.as_chunks::<16>() else {
            return None;
        };
        let (processed, unprocessed) = centroids.split_at_checked(processed)?;
        let read = |centroids: &[[u8; 16]]| {
            let centroid = |bytes: &[u8; 16]| Centroid::new(number(&bytes[..8]), number(&bytes[8..]));
            centroids.iter().map(centroid).collect()
        };
        let mut digest = Self::from_centroids(read(processed), read(unprocessed), compression, 0, 0);
        digest.set_min_max(number(&header[8..16]), number(&header[16..]));
        Some(digest)
    }

    /// `TDigest::weight(centroids)`: sequential sum of the weights.
    pub fn weight_of(centroids: &[Centroid]) -> f64 {
        let mut w = 0.0;
        for c in centroids {
            w += c.weight;
        }
        w
    }

    /// `TDigest::processedSize`.
    #[inline]
    pub fn processed_size(size: usize, compression: f64) -> usize {
        if size == 0 {
            (2.0 * compression.ceil()) as usize
        } else {
            size
        }
    }

    /// `TDigest::unprocessedSize`.
    #[inline]
    pub fn unprocessed_size(size: usize, compression: f64) -> usize {
        if size == 0 {
            (8.0 * compression.ceil()) as usize
        } else {
            size
        }
    }

    /// `TDigest::merge(const TDigest *other)`.
    pub fn merge(&mut self, other: &TDigest) {
        self.merge_many(&[other]);
    }

    /// `TDigest::add(std::vector<const TDigest *>)`: merges several digests, smallest
    /// `total_size()` first, in batches flushed at `kHighWater` centroids.
    pub fn merge_many(&mut self, digests: &[&TDigest]) {
        if digests.is_empty() {
            return;
        }
        // TDigestComparator: left->totalSize() > right->totalSize(), so the top is the smallest.
        let mut pq = StdPriorityQueue::new(|l: &&TDigest, r: &&TDigest| l.total_size() > r.total_size());
        for &td in digests {
            pq.push(td);
        }
        let mut batch: Vec<&TDigest> = Vec::with_capacity(digests.len());
        let mut total_size = 0usize;
        while !pq.is_empty() {
            let td = pq.top();
            batch.push(td);
            pq.pop();
            total_size += td.total_size();
            if total_size >= HIGH_WATER || pq.is_empty() {
                self.merge_processed(&batch);
                self.merge_unprocessed(&batch);
                self.process_if_necessary();
                batch.clear();
                total_size = 0;
            }
        }
        self.update_cumulative();
    }

    /// `TDigest::processed`.
    pub fn processed(&self) -> &[Centroid] {
        &self.processed
    }

    /// The processed centroids (sorted by mean). Call [`compress`](Self::compress) first to fold
    /// in unprocessed values, as `ApproxQuantileExportState` does.
    pub fn centroids(&self) -> &[Centroid] {
        &self.processed
    }

    /// `TDigest::unprocessed`.
    pub fn unprocessed(&self) -> &[Centroid] {
        &self.unprocessed
    }

    /// `TDigest::maxUnprocessed`.
    pub fn max_unprocessed(&self) -> usize {
        self.max_unprocessed
    }

    /// `TDigest::maxProcessed`.
    pub fn max_processed(&self) -> usize {
        self.max_processed
    }

    /// `TDigest::min`.
    pub fn min(&self) -> f64 {
        self.min
    }

    /// `TDigest::max`.
    pub fn max(&self) -> f64 {
        self.max
    }

    /// `TDigest::setMinMax`: overrides the tracked extremes (used when importing a state).
    pub fn set_min_max(&mut self, min: f64, max: f64) {
        self.min = min;
        self.max = max;
    }

    /// `TDigest::processedWeight`.
    pub fn processed_weight(&self) -> f64 {
        self.processed_weight
    }

    /// `TDigest::unprocessedWeight`.
    pub fn unprocessed_weight(&self) -> f64 {
        self.unprocessed_weight
    }

    /// `TDigest::haveUnprocessed`.
    pub fn have_unprocessed(&self) -> bool {
        !self.unprocessed.is_empty()
    }

    /// `TDigest::totalSize`: number of processed plus unprocessed centroids.
    pub fn total_size(&self) -> usize {
        self.processed.len() + self.unprocessed.len()
    }

    /// Total weight as a double (`processedWeight_ + unprocessedWeight_`).
    pub fn total_weight(&self) -> f64 {
        self.processed_weight + self.unprocessed_weight
    }

    /// `TDigest::totalWeight` exactly as C++ returns it: truncated to `long`.
    pub fn total_weight_truncated(&self) -> i64 {
        (self.processed_weight + self.unprocessed_weight) as i64
    }

    /// `TDigest::cdf`: processes pending values if needed, then [`cdf_processed`](Self::cdf_processed).
    pub fn cdf(&mut self, x: f64) -> f64 {
        if self.have_unprocessed() || self.is_dirty() {
            self.process();
        }
        self.cdf_processed(x)
    }

    /// `TDigest::isDirty`.
    pub fn is_dirty(&self) -> bool {
        self.processed.len() > self.max_processed || self.unprocessed.len() > self.max_unprocessed
    }

    /// `TDigest::cdfProcessed`: the cdf over the processed centroids only.
    pub fn cdf_processed(&self, x: f64) -> f64 {
        let min = self.min;
        let max = self.max;
        if self.processed.is_empty() {
            0.0
        } else if self.processed.len() == 1 {
            let width = max - min;
            if x < min {
                0.0
            } else if x > max {
                1.0
            } else if x - min <= width {
                0.5
            } else {
                (x - min) / (max - min)
            }
        } else {
            let n = self.processed.len();
            if x <= min {
                return 0.0;
            }
            if x >= max {
                return 1.0;
            }
            if x <= self.mean(0) {
                if self.mean(0) - min > 0.0 {
                    return (x - min) / (self.mean(0) - min) * self.weight(0) / self.processed_weight / 2.0;
                } else {
                    return 0.0;
                }
            }
            if x >= self.mean(n - 1) {
                if max - self.mean(n - 1) > 0.0 {
                    return 1.0
                        - (max - x) / (max - self.mean(n - 1)) * self.weight(n - 1) / self.processed_weight / 2.0;
                } else {
                    return 1.0;
                }
            }
            // std::upper_bound with CentroidComparator: first centroid with x < mean.
            #[allow(clippy::neg_cmp_op_on_partial_ord)]
            let i = self.processed.partition_point(|c| !(x < c.mean));
            let z1 = x - self.processed[i - 1].mean;
            let z2 = self.processed[i].mean - x;
            Self::weighted_average(self.cumulative[i - 1], z2, self.cumulative[i], z1) / self.processed_weight
        }
    }

    /// `TDigest::quantile`: processes pending values if needed, then
    /// [`quantile_processed`](Self::quantile_processed).
    pub fn quantile(&mut self, q: f64) -> f64 {
        if self.have_unprocessed() || self.is_dirty() {
            self.process();
        }
        self.quantile_processed(q)
    }

    /// `TDigest::quantileProcessed`: a quantile over the processed centroids only. NaN for
    /// `q` outside `[0, 1]` or an empty digest.
    pub fn quantile_processed(&self, q: f64) -> f64 {
        // Not `!(0.0..=1.0).contains(&q)`: a NaN `q` must fall through, as in C++.
        #[allow(clippy::manual_range_contains)]
        let out_of_range = q < 0.0 || q > 1.0;
        if out_of_range {
            return f64::NAN;
        }
        if self.processed.is_empty() {
            return f64::NAN;
        } else if self.processed.len() == 1 {
            return self.mean(0);
        }
        let n = self.processed.len();
        let index = q * self.processed_weight;
        if index <= self.weight(0) / 2.0 {
            return self.min + 2.0 * index / self.weight(0) * (self.mean(0) - self.min);
        }
        // std::lower_bound: first cumulative entry not less than index; it is >= 1 here since
        // cumulative[0] == weight(0) / 2 < index.
        let i = self.cumulative.partition_point(|&c| c < index);
        // C++ tests `iter + 1 != cumulative_.cend()`, i.e. i != n (cumulative has n + 1 entries).
        // i == n + 1 (index above every cumulative entry through rounding) would read out of bounds
        // in C++; it is routed to the tail branch here.
        if i < n {
            let z1 = index - self.cumulative[i - 1];
            let z2 = self.cumulative[i] - index;
            return Self::weighted_average(self.mean(i - 1), z2, self.mean(i), z1);
        }
        let z1 = index - self.processed_weight - self.weight(n - 1) / 2.0;
        let z2 = self.weight(n - 1) / 2.0 - z1;
        Self::weighted_average(self.mean(n - 1), z1, self.max, z2)
    }

    /// `TDigest::compression`.
    pub fn compression(&self) -> f64 {
        self.compression
    }

    /// `TDigest::compress`: folds all unprocessed values into the processed centroids.
    pub fn compress(&mut self) {
        self.process();
    }

    /// `TDigest::add(Value x)`: adds `x` with weight 1.
    pub fn add_value(&mut self, x: f64) {
        self.add(x, 1.0);
    }

    /// `TDigest::add(Value x, Weight w)`: buffers a centroid, processing when the buffers overflow.
    /// Returns `false` (and ignores the value) for NaN. Note that `min`/`max` are only updated
    /// when the buffer is processed.
    pub fn add(&mut self, x: f64, w: f64) -> bool {
        if x.is_nan() {
            return false;
        }
        self.unprocessed.push(Centroid::new(x, w));
        self.unprocessed_weight += w;
        self.process_if_necessary();
        true
    }

    /// `TDigest::add(iter, end)` over a centroid range: appends centroids to the unprocessed
    /// buffer, processing each time it fills up.
    ///
    /// Faithful to the C++, this does **not** add the centroids' weight to the unprocessed weight,
    /// so the processed weight ends up too small. The C++ baseline does not call it.
    pub fn add_centroids(&mut self, centroids: &[Centroid]) {
        let mut iter = 0usize;
        let end = centroids.len();
        while iter != end {
            let diff = end - iter;
            // size_t arithmetic: wraps (to a huge room) if the buffer is already over capacity.
            let room = self.max_unprocessed.wrapping_sub(self.unprocessed.len());
            let mid = iter + diff.min(room);
            self.unprocessed.extend_from_slice(&centroids[iter..mid]);
            iter = mid;
            if self.unprocessed.len() >= self.max_unprocessed {
                self.process();
            }
        }
    }

    /// `TDigest::mean(i)`.
    #[inline]
    fn mean(&self, i: usize) -> f64 {
        self.processed[i].mean
    }

    /// `TDigest::weight(i)`.
    #[inline]
    fn weight(&self, i: usize) -> f64 {
        self.processed[i].weight
    }

    /// `TDigest::mergeUnprocessed`: appends every digest's unprocessed centroids, in batch order.
    fn merge_unprocessed(&mut self, tdigests: &[&TDigest]) {
        for td in tdigests {
            self.unprocessed.extend_from_slice(&td.unprocessed);
            self.unprocessed_weight += td.unprocessed_weight;
        }
    }

    /// `TDigest::mergeProcessed`: k-way merge of the batch's processed centroids and our own
    /// through a `std::priority_queue` (see [`StdPriorityQueue`] for the tie order).
    fn merge_processed(&mut self, tdigests: &[&TDigest]) {
        if tdigests.is_empty() {
            return;
        }
        let own = std::mem::take(&mut self.processed);
        let mut lists: Vec<&[Centroid]> = Vec::with_capacity(tdigests.len() + 1);
        let mut total = 0usize;
        for td in tdigests {
            let sorted = &td.processed;
            if !sorted.is_empty() {
                lists.push(sorted);
                total += sorted.len();
                self.processed_weight += td.processed_weight;
            }
        }
        if total == 0 {
            self.processed = own;
            return;
        }
        if !own.is_empty() {
            lists.push(&own);
            total += own.len();
        }
        // CentroidList = (list, position); CentroidListComparator: left.mean > right.mean.
        let mean_at = |e: &(usize, usize)| lists[e.0][e.1].mean;
        let mut pq = StdPriorityQueue::new(|l: &(usize, usize), r: &(usize, usize)| mean_at(l) > mean_at(r));
        for (li, _) in lists.iter().enumerate() {
            pq.push((li, 0usize));
        }
        let mut sorted = Vec::with_capacity(total);
        while !pq.is_empty() {
            let best = pq.top();
            pq.pop();
            sorted.push(lists[best.0][best.1]);
            let next = (best.0, best.1 + 1);
            if next.1 != lists[best.0].len() {
                pq.push(next);
            }
        }
        drop(pq);
        self.processed = sorted;
        if let (Some(first), Some(last)) = (self.processed.first(), self.processed.last()) {
            self.min = std_min(self.min, first.mean);
            self.max = std_max(self.max, last.mean);
        }
    }

    /// `TDigest::processIfNecessary`.
    #[inline]
    fn process_if_necessary(&mut self) {
        if self.is_dirty() {
            self.process();
        }
    }

    /// `TDigest::updateCumulative`: midpoint-cumulative weights, `n + 1` entries.
    fn update_cumulative(&mut self) {
        self.cumulative.clear();
        let mut previous = 0.0;
        for c in &self.processed {
            let current = c.weight;
            let half_current = current / 2.0;
            self.cumulative.push(previous + half_current);
            previous += current;
        }
        self.cumulative.push(previous);
    }

    /// `TDigest::process`: merges the unprocessed and processed centroids and re-compresses them.
    ///
    /// Sorting: C++ uses `std::sort` (unstable) on the unprocessed buffer, then `std::inplace_merge`
    /// (stable; on ties the sorted unprocessed centroids precede the processed ones). A stable sort
    /// is used here. Elements that compare equal have the same mean; unprocessed centroids added by
    /// The C++ baseline all have weight 1, so equal-mean elements are indistinguishable and any sort gives
    /// the same result. The one exception is `-0.0` vs `0.0` (equal under `<`), whose relative
    /// order after `std::sort` is unspecified; this port keeps insertion order.
    ///
    /// On an empty digest C++ reads `unprocessed_[0]` out of bounds; here it is a no-op.
    fn process(&mut self) {
        if self.unprocessed.is_empty() && self.processed.is_empty() {
            return;
        }
        self.processed_weight += self.unprocessed_weight;
        self.unprocessed_weight = 0.0;
        let mut unprocessed = std::mem::take(&mut self.unprocessed);
        if unprocessed.is_sorted_by(|a, b| a.mean <= b.mean) {
            self.compress_with(&unprocessed);
        } else if unprocessed.iter().all(|c| c.weight == 1.0) {
            let mut values: Vec<f64> = unprocessed.iter().map(|c| c.mean).collect();
            sort_block(&mut values);
            self.compress_with(&values);
        } else {
            unprocessed.sort_by(cmp_mean);
            self.compress_with(&unprocessed);
        }
        unprocessed.clear();
        self.unprocessed = unprocessed;
    }

    /// What adding the [`DIGEST_BLOCK`] values of `block` one by one does, which [`sort_block`] sorted, to a digest of
    /// compression 100 without unprocessed values: the last of them has it process them all.
    ///
    /// (The processed centroids alone never do. Any two that follow each other span more than one of the 100 steps of
    /// the scale [`Self::integrated_location`], or they would be one, and so there are fewer than 200.)
    pub fn fold_block(&mut self, block: &[f64]) {
        debug_assert!(self.unprocessed.is_empty() && self.processed.len() <= self.max_processed);
        debug_assert_eq!(block.len(), self.max_unprocessed + 1);
        self.processed_weight += block.len() as f64;
        self.compress_with(block);
    }

    /// Takes out the unprocessed values, in the order they came, if they are values of weight 1.
    pub fn take_values(&mut self) -> Option<Vec<f64>> {
        if self.unprocessed.iter().any(|c| c.weight != 1.0) {
            return None;
        }
        self.unprocessed_weight = 0.0;
        Some(self.unprocessed.drain(..).map(|c| c.mean).collect())
    }

    /// `std::inplace_merge` of `sorted` and the processed centroids, taking one of these only when it is strictly less,
    /// and what `process` makes of them: `processed_weight` counts both already.
    fn compress_with<T: Weighted>(&mut self, sorted: &[T]) {
        let own = std::mem::take(&mut self.processed);
        let mut processed = Vec::with_capacity(self.max_processed);
        let total = self.processed_weight;
        let (mut at, mut from) = (0, 0);
        let first = match (sorted.first(), own.first()) {
            (Some(new), Some(old)) if old.mean < new.centroid().mean => {
                from = 1;
                *old
            }
            (Some(new), _) => {
                at = 1;
                new.centroid()
            }
            (None, Some(old)) => {
                from = 1;
                *old
            }
            (None, None) => return,
        };
        let mut end = Compression {
            digest: self,
            last: first,
            weight: first.weight,
            limit: total * self.integrated_q(1.0),
            total,
        };
        for old in &own[from..] {
            while let Some(new) = sorted.get(at).map(T::centroid)
                && old.mean >= new.mean
            {
                end.take(new, &mut processed);
                at += 1;
            }
            end.take(*old, &mut processed);
        }
        end.take_all(&sorted[at..], &mut processed);
        let last = end.last;
        processed.push(last);
        self.min = std_min(self.min, processed[0].mean);
        self.max = std_max(self.max, last.mean);
        self.processed = processed;
        self.update_cumulative();
    }

    /// Up to which weight the centroid goes that starts after `weight` of `total`.
    #[inline(never)]
    fn limit_after(&self, weight: f64, total: f64) -> f64 {
        let k1 = self.integrated_location(weight / total);
        total * self.integrated_q(k1 + 1.0)
    }

    /// `TDigest::integratedLocation`: maps a quantile to the centroid scale k.
    #[inline]
    fn integrated_location(&self, q: f64) -> f64 {
        self.compression * ((2.0 * q - 1.0).asin() + PI / 2.0) / PI
    }

    /// `TDigest::integratedQ`: inverse of `integrated_location`, clamped at the compression.
    #[inline]
    fn integrated_q(&self, k: f64) -> f64 {
        ((std_min(k, self.compression) * PI / self.compression - PI / 2.0).sin() + 1.0) / 2.0
    }

    /// `TDigest::weightedAverage`.
    #[inline]
    fn weighted_average(x1: f64, w1: f64, x2: f64, w2: f64) -> f64 {
        if x1 <= x2 {
            Self::weighted_average_sorted(x1, w1, x2, w2)
        } else {
            Self::weighted_average_sorted(x2, w2, x1, w1)
        }
    }

    /// `TDigest::weightedAverageSorted`.
    #[inline]
    fn weighted_average_sorted(x1: f64, w1: f64, x2: f64, w2: f64) -> f64 {
        let x = (x1 * w1 + x2 * w2) / (w1 + w2);
        std_max(x1, std_min(x, x2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(td: &TDigest) -> Vec<(u64, u64)> {
        td.processed()
            .iter()
            .map(|c| (c.mean().to_bits(), c.weight().to_bits()))
            .collect()
    }

    /// `TDigest::process` as it reads in C++, which the digest did before it folded sorted values.
    fn process_plainly(td: &mut TDigest) {
        td.unprocessed.sort_by(cmp_mean);
        let (mut i, mut j) = (0, 0);
        let mut merged = Vec::new();
        while i < td.unprocessed.len() || j < td.processed.len() {
            let old = td.processed.get(j);
            if old.is_some_and(|old| td.unprocessed.get(i).is_none_or(|new| old.mean < new.mean)) {
                merged.push(td.processed[j]);
                j += 1;
            } else {
                merged.push(td.unprocessed[i]);
                i += 1;
            }
        }
        td.processed_weight += td.unprocessed_weight;
        td.unprocessed_weight = 0.0;
        td.unprocessed.clear();
        td.processed = vec![merged[0]];
        let mut w_so_far = merged[0].weight;
        let mut w_limit = td.processed_weight * td.integrated_q(1.0);
        for centroid in &merged[1..] {
            let projected_w = w_so_far + centroid.weight;
            if projected_w <= w_limit {
                w_so_far = projected_w;
                td.processed.last_mut().unwrap().add(centroid);
            } else {
                let k1 = td.integrated_location(w_so_far / td.processed_weight);
                w_limit = td.processed_weight * td.integrated_q(k1 + 1.0);
                w_so_far += centroid.weight;
                td.processed.push(*centroid);
            }
        }
        td.min = std_min(td.min, td.processed[0].mean);
        td.max = std_max(td.max, td.processed[td.processed.len() - 1].mean);
        td.update_cumulative();
    }

    /// A digest read back from its bytes takes more values as the one that was written, wherever that was.
    #[test]
    fn a_digest_goes_on_from_its_bytes() {
        let value = |at: usize| ((at * 7919) % 100_003) as f64 / 7.0;
        for written in [0, 1, 150, 201, 800, 801, 802, 5000] {
            let mut one = TDigest::new(100.0);
            (0..written).for_each(|at| one.add_value(value(at)));
            let mut read = TDigest::from_bytes(100.0, &one.write_bytes()).unwrap();
            for at in written..written + 3000 {
                one.add_value(value(at));
                read.add_value(value(at));
            }
            assert_eq!(one.write_bytes(), read.write_bytes(), "{written} values");
        }
    }

    #[test]
    fn blocks_give_what_single_values_give() {
        let mut state = 7_u64;
        let mut random = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        let mut most = 0;
        for shape in 0..7 {
            let count = 60 * DIGEST_BLOCK + 300;
            let values: Vec<f64> = (0..count)
                .map(|at| match shape {
                    0 => random() as f64 / 1e3,
                    1 => at as f64,
                    2 => -(at as f64),
                    // few values, both zeros among them
                    3 => [-0.0, 0.0, 1.5, -1.5][random() as usize % 4],
                    4 => 7.0,
                    // far apart
                    5 => f64::from_bits(random() << 31).clamp(-1e300, 1e300),
                    _ => (random() as f64 / 1e6).exp().min(1e300) * if random() % 2 == 0 { -1.0 } else { 1.0 },
                })
                .map(|v| if v.is_nan() { 0.0 } else { v })
                .collect();
            let (mut plain, mut single, mut blocks) = (TDigest::new(100.0), TDigest::new(100.0), TDigest::new(100.0));
            for &value in &values {
                plain.unprocessed.push(Centroid::new(value, 1.0));
                plain.unprocessed_weight += 1.0;
                if plain.is_dirty() {
                    process_plainly(&mut plain);
                }
                single.add_value(value);
            }
            let mut whole = values.chunks_exact(DIGEST_BLOCK);
            for block in whole.by_ref() {
                let mut block = block.to_vec();
                sort_block(&mut block);
                blocks.fold_block(&block);
                most = most.max(blocks.processed.len());
            }
            whole.remainder().iter().for_each(|&value| blocks.add_value(value));
            process_plainly(&mut plain);
            for td in [&mut single, &mut blocks] {
                td.compress();
                assert_eq!(bits(td), bits(&plain), "shape {shape}");
                assert_eq!(
                    (td.min.to_bits(), td.max.to_bits()),
                    (plain.min.to_bits(), plain.max.to_bits())
                );
                assert_eq!(td.processed_weight, count as f64);
                assert_eq!(td.quantile(0.3).to_bits(), plain.quantile_processed(0.3).to_bits());
            }
        }
        // the processed centroids alone never have a digest process
        assert!(most < 200, "{most}");
    }

    #[test]
    fn values_of_a_digest_come_out_in_order() {
        let mut td = TDigest::new(100.0);
        (0..DIGEST_BLOCK + 3).rev().for_each(|v| td.add_value(v as f64));
        assert_eq!(td.take_values(), Some(vec![2.0, 1.0, 0.0]));
        assert_eq!((td.unprocessed_weight, td.processed_weight), (0.0, DIGEST_BLOCK as f64));
        td.add(1.0, 2.0);
        assert_eq!(td.take_values(), None);
    }

    /// The `max` of states that older versions saved of no value above zero, on their own and merged.
    #[test]
    fn a_state_with_the_old_start_as_its_max() {
        let state = |max: f64, means: &[f64]| {
            let centroids = means.iter().map(|&mean| Centroid::new(mean, 1.0)).collect();
            TDigest::from_parts(100.0, means.first().copied().unwrap_or(f64::MAX), max, centroids)
        };
        let old = state(f64::MIN_POSITIVE, &[-3.0, -2.0, -1.0]);
        assert_eq!((old.max(), old.quantile_processed(1.0)), (-1.0, -1.0));
        assert_eq!(state(f64::MIN_POSITIVE, &[-1.0, 0.0]).max(), 0.0);
        // another `max` stays, also above the last centroid
        assert_eq!(state(5.0, &[-3.0, 4.0]).max(), 5.0);
        // so does that number where it is the largest value
        for means in [&[-1.0, f64::MIN_POSITIVE][..], &[f64::MIN_POSITIVE], &[5e-324]] {
            assert_eq!(state(f64::MIN_POSITIVE, means).max(), f64::MIN_POSITIVE);
        }
        let none = state(f64::MIN_POSITIVE, &[]);
        for (other, max) in [(&[-7.0, -5.0], -1.0), (&[-7.0, 5.0], 5.0)] {
            let mut merged = TDigest::new(100.0);
            merged.merge_many(&[&none, &old, &state(other[1], other)]);
            assert_eq!((merged.max(), merged.quantile(1.0)), (max, max));
        }
    }

    #[test]
    fn quantiles_of_1_to_1000() {
        let mut td = TDigest::new(100.0);
        for i in 1..=1000 {
            td.add_value(i as f64);
        }
        let median = td.quantile(0.5);
        let p99 = td.quantile(0.99);
        assert!((median - 500.5).abs() < 2.0, "median {median}");
        assert!((p99 - 990.5).abs() < 2.0, "p99 {p99}");
        assert_eq!(td.min(), 1.0);
        assert_eq!(td.max(), 1000.0);
        assert_eq!(td.total_weight(), 1000.0);
        assert!(td.processed().len() <= td.max_processed());
        assert!(td.processed().windows(2).all(|w| w[0].mean() <= w[1].mean()));
    }

    #[test]
    fn single_value() {
        let mut td = TDigest::new(100.0);
        td.add_value(42.0);
        assert_eq!(td.quantile(0.0), 42.0);
        assert_eq!(td.quantile(0.5), 42.0);
        assert_eq!(td.quantile(1.0), 42.0);
        assert!(td.quantile(1.5).is_nan());
        assert_eq!(td.min(), 42.0);
        assert_eq!(td.max(), 42.0);
        assert_eq!(td.cdf(42.0), 0.5);
    }

    #[test]
    fn empty_and_nan() {
        let mut td = TDigest::new(100.0);
        assert!(!td.add(f64::NAN, 1.0));
        td.compress();
        assert!(td.quantile(0.5).is_nan());
        assert_eq!(td.max(), f64::MIN);
    }

    #[test]
    fn merge_small_is_exact() {
        // Below the unprocessed capacity nothing is processed before the merge, so merging only
        // concatenates the buffers in the same order as adding everything to one digest.
        let values: Vec<f64> = (0..700).map(|i| ((i * 7919) % 1000) as f64 * 0.5).collect();
        let (mut a, mut b, mut all) = (TDigest::new(100.0), TDigest::new(100.0), TDigest::new(100.0));
        for (i, &v) in values.iter().enumerate() {
            if i < 300 {
                a.add_value(v);
            } else {
                b.add_value(v);
            }
            all.add_value(v);
        }
        a.merge(&b);
        a.compress();
        all.compress();
        assert_eq!(bits(&a), bits(&all));
        for q in [0.0, 0.1, 0.5, 0.9, 0.99, 1.0] {
            assert_eq!(a.quantile(q).to_bits(), all.quantile(q).to_bits());
        }
    }

    #[test]
    fn merge_large_is_close() {
        let (mut a, mut b, mut all) = (TDigest::new(100.0), TDigest::new(100.0), TDigest::new(100.0));
        for i in 1..=10000 {
            let v = i as f64;
            if i % 2 == 0 {
                a.add_value(v);
            } else {
                b.add_value(v);
            }
            all.add_value(v);
        }
        a.merge(&b);
        assert_eq!(a.total_weight(), 10000.0);
        for q in [0.01, 0.25, 0.5, 0.75, 0.99] {
            let (x, y) = (a.quantile(q), all.quantile(q));
            assert!((x - y).abs() < 20.0, "q={q}: {x} vs {y}");
        }
        assert_eq!(a.min(), 1.0);
        assert_eq!(a.max(), 10000.0);
    }

    #[test]
    fn export_import_roundtrip() {
        let mut td = TDigest::new(100.0);
        for i in 0..5000 {
            td.add_value(((i * 37) % 5000) as f64);
        }
        td.compress();
        let imported = TDigest::from_parts(100.0, td.min(), td.max(), td.centroids().to_vec());
        let mut imported2 = imported.clone();
        for q in [0.0, 0.3, 0.5, 0.97, 1.0] {
            assert_eq!(td.quantile(q).to_bits(), imported2.quantile(q).to_bits());
        }
        // Merging two imported states goes through the two-list priority-queue merge.
        let mut m = imported.clone();
        m.merge(&imported);
        assert_eq!(m.total_weight(), 10000.0);
        assert!((m.quantile(0.5) - td.quantile(0.5)).abs() < 1e-9 * 5000.0 + 1.0);
    }

    #[test]
    fn heap_matches_std_semantics() {
        // Distinct priorities must come out in order regardless of tie handling.
        let mut pq = StdPriorityQueue::new(|a: &i32, b: &i32| a > b);
        for v in [5, 3, 9, 1, 7, 2, 8, 6, 4, 0] {
            pq.push(v);
        }
        let mut out = Vec::new();
        while !pq.is_empty() {
            out.push(pq.top());
            pq.pop();
        }
        assert_eq!(out, (0..10).collect::<Vec<_>>());
    }
}
