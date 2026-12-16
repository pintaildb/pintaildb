// Ported from cpp-baseline/src/common/gzip/deflate.cpp and
// cpp-baseline/src/include/duckdb/common/gzip/deflate_internal.hpp
// @ b7012bb2ec9 (C++ main, PR 29654; newer than rust-port-baseline)
//
// The C++ baseline's own DEFLATE encoder, which replaced miniz: hash-chain matching with lazy evaluation and
// per-block choice of stored, fixed or dynamic Huffman codes. Its output must match the C++ encoder byte for
// byte, as the sizes of the gzip files and GZIP Parquet pages it writes show in tests.

/// RFC 1951 3.2.7: the order the code lengths of the code length alphabet are sent in.
const PRECODE_ORDER: [u8; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];

const MAX_CODEWORD_LENGTH: u32 = 15;
const WINDOW_SIZE: u32 = 32768;
const WINDOW_MASK: u32 = WINDOW_SIZE - 1;
/// The hash chain slot of a position is recycled `WINDOW_SIZE` positions later, so that is the maximum
/// distance + 1.
const MAX_MATCH_DIST: u32 = WINDOW_SIZE - 1;
const MIN_MATCH: u32 = 4;
const MAX_MATCH: u32 = 258;
const HASH_BITS: u32 = 15;
const MAX_TOKENS: usize = 1 << 15;
const TOKEN_MATCH: u32 = 0x8000_0000;
const SEGMENT_SIZE: usize = 1 << 18;
const ONE_SHOT_SEGMENT_SIZE: usize = 1 << 30;
/// Positions are 32 bit: restart the position numbering before they overflow.
const POSITION_LIMIT: u32 = 0x7F00_0000;
const NUM_LITLEN_SYMBOLS: usize = 286;
const NUM_DIST_SYMBOLS: usize = 30;
const INPUT_CAPACITY: usize = WINDOW_SIZE as usize + SEGMENT_SIZE;

/// The parameters of a compression level: zlib's configuration table.
#[derive(Clone, Copy)]
struct LevelParams {
    good: u32,
    lazy: u32,
    nice: u32,
    chain: u32,
    greedy: bool,
}

const fn params(good: u32, lazy: u32, nice: u32, chain: u32, greedy: bool) -> LevelParams {
    LevelParams {
        good,
        lazy,
        nice,
        chain,
        greedy,
    }
}

const DEFLATE_LEVELS: [LevelParams; 10] = [
    params(0, 0, 0, 0, true),
    params(4, 4, 8, 4, true),
    params(4, 5, 16, 8, true),
    params(4, 6, 32, 32, true),
    params(4, 4, 16, 16, false),
    params(8, 16, 32, 32, false),
    params(8, 16, 128, 128, false),
    params(8, 32, 128, 256, false),
    params(32, 128, 258, 1024, false),
    params(32, 258, 258, 4096, false),
];

/// Reverses the lowest `bits` (<= 16) bits of `value`.
const fn reverse_code_bits(value: u32, bits: u32) -> u32 {
    let mut v = value;
    v = ((v >> 1) & 0x5555) | ((v & 0x5555) << 1);
    v = ((v >> 2) & 0x3333) | ((v & 0x3333) << 2);
    v = ((v >> 4) & 0x0F0F) | ((v & 0x0F0F) << 4);
    v = ((v >> 8) & 0x00FF) | ((v & 0x00FF) << 8);
    (v & 0xFFFF) >> (16 - bits)
}

/// The length slots and the fixed Huffman codes, computed at compile time.
struct CodeTables {
    len_slot: [u8; 256],
    fixed_litlen_code: [u16; 288],
    fixed_litlen_len: [u8; 288],
    fixed_dist_code: [u16; 32],
}

impl CodeTables {
    const fn new() -> Self {
        let mut len_slot = [0u8; 256];
        let mut slot = 0;
        while slot < 28 {
            let mut i = 0;
            while i < (1 << LENGTH_EXTRA[slot]) {
                len_slot[LENGTH_BASE[slot] as usize - 3 + i] = slot as u8;
                i += 1;
            }
            slot += 1;
        }
        len_slot[255] = 28;
        let mut fixed_litlen_len = [0u8; 288];
        let mut i = 0;
        while i < 288 {
            fixed_litlen_len[i] = if i < 144 {
                8
            } else if i < 256 {
                9
            } else if i < 280 {
                7
            } else {
                8
            };
            i += 1;
        }
        let mut count = [0u32; 16];
        i = 0;
        while i < 288 {
            count[fixed_litlen_len[i] as usize] += 1;
            i += 1;
        }
        let mut next_code = [0u32; 16];
        let mut code = 0;
        let mut bits = 1;
        while bits <= 15 {
            code = (code + count[bits - 1]) << 1;
            next_code[bits] = code;
            bits += 1;
        }
        let mut fixed_litlen_code = [0u16; 288];
        i = 0;
        while i < 288 {
            let len = fixed_litlen_len[i] as usize;
            fixed_litlen_code[i] = reverse_code_bits(next_code[len], len as u32) as u16;
            next_code[len] += 1;
            i += 1;
        }
        let mut fixed_dist_code = [0u16; 32];
        i = 0;
        while i < 32 {
            fixed_dist_code[i] = reverse_code_bits(i as u32, 5) as u16;
            i += 1;
        }
        Self {
            len_slot,
            fixed_litlen_code,
            fixed_litlen_len,
            fixed_dist_code,
        }
    }
}

const CODE_TABLES: CodeTables = CodeTables::new();

/// Assigns canonical codewords (bit-reversed for LSB-first output) to code lengths.
fn assign_codes(lens: &[u8], codes: &mut [u16]) {
    let mut count = [0u32; 16];
    for &len in lens {
        count[usize::from(len)] += 1;
    }
    count[0] = 0;
    let mut next_code = [0u32; 16];
    let mut code = 0;
    for bits in 1..=MAX_CODEWORD_LENGTH as usize {
        code = (code + count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    for (len, out) in lens.iter().zip(codes.iter_mut()) {
        let len = usize::from(*len);
        *out = if len == 0 {
            0
        } else {
            let code = reverse_code_bits(next_code[len], len as u32) as u16;
            next_code[len] += 1;
            code
        };
    }
}

/// Computes length-limited Huffman code lengths. At least two symbols always receive a code, so that the
/// resulting code is complete.
pub fn build_code_lengths(freq: &[u32], max_bits: u32, lens: &mut [u8]) {
    let num_symbols = freq.len();
    lens[..num_symbols].fill(0);
    let mut keys: Vec<u64> = freq
        .iter()
        .enumerate()
        .filter(|(_, f)| **f != 0)
        .map(|(i, f)| (u64::from(*f) << 16) | i as u64)
        .collect();
    let count = keys.len();
    if num_symbols < 2 {
        // no complete code is possible
        if num_symbols == 1 {
            lens[0] = 1;
        }
        return;
    }
    if count < 2 {
        let symbol = if count == 1 { (keys[0] & 0xFFFF) as usize } else { 0 };
        lens[symbol] = 1;
        lens[if symbol == 0 { 1 } else { 0 }] = 1;
        return;
    }
    // the keys are distinct (the symbol is in the low bits), so the order is the one std::sort gives
    keys.sort_unstable();

    // two-queue Huffman construction: leaves are sorted, internal nodes are created in increasing weight order
    let nodes = 2 * count;
    let mut weight = vec![0u64; nodes];
    let mut parent = vec![0usize; nodes];
    let mut depth = vec![0u32; nodes];
    for (w, key) in weight.iter_mut().zip(&keys) {
        *w = key >> 16;
    }
    let mut leaf = 0;
    let mut internal = count;
    let mut next_internal = count;
    for _ in 0..count - 1 {
        let mut picked = [0usize; 2];
        for p in &mut picked {
            if leaf < count && (internal >= next_internal || weight[leaf] <= weight[internal]) {
                *p = leaf;
                leaf += 1;
            } else {
                *p = internal;
                internal += 1;
            }
        }
        weight[next_internal] = weight[picked[0]] + weight[picked[1]];
        parent[picked[0]] = next_internal;
        parent[picked[1]] = next_internal;
        next_internal += 1;
    }
    let root = next_internal - 1;
    depth[root] = 0;
    for i in (0..root).rev() {
        depth[i] = depth[parent[i]] + 1;
    }

    let max_bits_us = max_bits as usize;
    let mut length_count = [0u32; MAX_CODEWORD_LENGTH as usize + 1];
    // every node below the maximum depth (leaf or not) adds to the overflow, as limiting the depth of a node
    // also limits the depth of its descendants
    let mut overflow = depth[..=root].iter().filter(|d| **d > max_bits).count() as i64;
    for d in &depth[..count] {
        length_count[(*d).min(max_bits) as usize] += 1;
    }
    // reduce the length of the over-long codes while keeping the Kraft sum at exactly one
    while overflow > 0 {
        let mut bits = max_bits_us - 1;
        while length_count[bits] == 0 {
            bits -= 1;
        }
        length_count[bits] -= 1;
        length_count[bits + 1] += 2;
        length_count[max_bits_us] -= 1;
        overflow -= 2;
    }
    // the rarest symbols get the longest codes
    let mut idx = 0;
    for bits in (1..=max_bits_us).rev() {
        for _ in 0..length_count[bits] {
            lens[(keys[idx] & 0xFFFF) as usize] = bits as u8;
            idx += 1;
        }
    }
}

fn load_le32(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
}

fn load_le64(data: &[u8], pos: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[pos..pos + 8]);
    u64::from_le_bytes(bytes)
}

/// The length of the common prefix of `data[a..]` and `data[b..]`, at most `max_len`.
fn common_prefix(data: &[u8], a: usize, b: usize, max_len: u32) -> u32 {
    let max_len = max_len as usize;
    let mut k = 0;
    while k + 8 <= max_len {
        let x = load_le64(data, a + k) ^ load_le64(data, b + k);
        if x != 0 {
            return (k + (x.trailing_zeros() >> 3) as usize) as u32;
        }
        k += 8;
    }
    while k < max_len && data[a + k] == data[b + k] {
        k += 1;
    }
    k as u32
}

fn dist_slot(dist: u32) -> u32 {
    let x = dist - 1;
    if x < 4 {
        return x;
    }
    let top = 31 - x.leading_zeros();
    2 * top + ((x >> (top - 1)) & 1)
}

fn hash(value: u32) -> usize {
    (value.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize
}

/// Block-based DEFLATE (RFC 1951) encoder: hash-chain matching with lazy evaluation and dynamic Huffman codes.
/// Use either [`DeflateCompressor::compress`] once, or [`DeflateCompressor::write`] and then
/// [`DeflateCompressor::finish`], taking the bytes out with [`DeflateCompressor::output`] and
/// [`DeflateCompressor::clear_output`].
pub struct DeflateCompressor {
    // bit output
    out: Vec<u8>,
    bit_acc: u64,
    bit_count: u32,

    params: LevelParams,
    head: Vec<u32>,
    prev: Vec<u32>,
    /// Position of `data[0]` in the hash chain numbering.
    bias: u32,

    tokens: Vec<u32>,
    litlen_freq: [u32; NUM_LITLEN_SYMBOLS],
    dist_freq: [u32; NUM_DIST_SYMBOLS],

    // codes of the current block
    litlen_len: [u8; 288],
    litlen_code: [u16; 288],
    dist_len: [u8; 32],
    dist_code: [u16; 32],

    // streaming input
    input_buf: Vec<u8>,
    input_fill: usize,
    input_history: usize,
    finished: bool,
}

impl std::fmt::Debug for DeflateCompressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeflateCompressor")
            .field("output", &self.out.len())
            .finish_non_exhaustive()
    }
}

impl Default for DeflateCompressor {
    fn default() -> Self {
        Self::new(6)
    }
}

impl DeflateCompressor {
    /// `level`: 1 (fastest) to 9 (best compression); others are clamped into that range.
    pub fn new(level: i32) -> Self {
        let level = level.clamp(1, 9) as usize;
        Self {
            out: Vec::new(),
            bit_acc: 0,
            bit_count: 0,
            params: DEFLATE_LEVELS[level],
            head: vec![0; 1 << HASH_BITS],
            prev: vec![0; WINDOW_SIZE as usize],
            bias: 1,
            tokens: Vec::with_capacity(MAX_TOKENS),
            litlen_freq: [0; NUM_LITLEN_SYMBOLS],
            dist_freq: [0; NUM_DIST_SYMBOLS],
            litlen_len: [0; 288],
            litlen_code: [0; 288],
            dist_len: [0; 32],
            dist_code: [0; 32],
            input_buf: Vec::new(),
            input_fill: 0,
            input_history: 0,
            finished: false,
        }
    }

    /// Upper bound on the compressed size of `input_size` bytes.
    pub fn max_compressed_size(input_size: usize) -> usize {
        input_size + (input_size >> 11) + 128
    }

    /// One-shot: `input` as a complete DEFLATE stream. Not to be combined with `write` / `finish`.
    pub fn compress(&mut self, input: &[u8]) -> Vec<u8> {
        self.out = Vec::with_capacity(Self::max_compressed_size(input.len()));
        self.bit_acc = 0;
        self.bit_count = 0;
        let mut offset = 0;
        loop {
            let size = (input.len() - offset).min(ONE_SHOT_SEGMENT_SIZE);
            let last = offset + size == input.len();
            self.reset_match_finder();
            self.process(&input[offset..offset + size], 0, size as u32, last);
            offset += size;
            if offset >= input.len() {
                break;
            }
        }
        self.align_to_byte();
        std::mem::take(&mut self.out)
    }

    /// Streaming: adds input. Compressed bytes accumulate in [`DeflateCompressor::output`].
    pub fn write(&mut self, mut input: &[u8]) {
        if self.input_buf.is_empty() {
            self.input_buf = vec![0; INPUT_CAPACITY];
        }
        while !input.is_empty() {
            let chunk = input.len().min(INPUT_CAPACITY - self.input_fill);
            self.input_buf[self.input_fill..self.input_fill + chunk].copy_from_slice(&input[..chunk]);
            self.input_fill += chunk;
            input = &input[chunk..];
            if self.input_fill == INPUT_CAPACITY {
                self.stream_process(false);
            }
        }
    }

    /// Streaming: compresses the rest of the input and ends the stream.
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        if self.input_buf.is_empty() {
            self.input_buf = vec![0; INPUT_CAPACITY];
        }
        self.stream_process(true);
        self.align_to_byte();
        self.finished = true;
    }

    /// Compressed bytes that were produced and not yet released.
    pub fn output(&self) -> &[u8] {
        &self.out
    }

    /// Releases the output, once it was consumed.
    pub fn clear_output(&mut self) {
        self.out.clear();
    }

    fn reset_match_finder(&mut self) {
        self.head.fill(0);
        self.bias = 1;
    }

    fn put(&mut self, value: u64, bits: u32) {
        self.bit_acc |= value << self.bit_count;
        self.bit_count += bits;
    }

    /// `StoreLE64` and advancing past the whole bytes: the same bytes, appended.
    fn flush_bits(&mut self) {
        let bytes = (self.bit_count >> 3) as usize;
        self.out.extend_from_slice(&self.bit_acc.to_le_bytes()[..bytes]);
        self.bit_acc = if bytes == 8 { 0 } else { self.bit_acc >> (bytes * 8) };
        self.bit_count &= 7;
    }

    fn put_and_flush(&mut self, value: u64, bits: u32) {
        self.put(value, bits);
        self.flush_bits();
    }

    fn align_to_byte(&mut self) {
        self.put_and_flush(0, (8 - self.bit_count) & 7);
    }

    fn add_literal(&mut self, value: u8) {
        self.tokens.push(u32::from(value));
        self.litlen_freq[usize::from(value)] += 1;
    }

    fn add_match(&mut self, length: u32, dist: u32) {
        self.tokens.push(TOKEN_MATCH | ((dist - 1) << 8) | (length - 3));
        self.litlen_freq[257 + usize::from(CODE_TABLES.len_slot[(length - 3) as usize])] += 1;
        self.dist_freq[dist_slot(dist) as usize] += 1;
    }

    fn insert_position(&mut self, data: &[u8], pos: u32) {
        let h = hash(load_le32(data, pos as usize));
        let abs_pos = self.bias + pos;
        self.prev[(abs_pos & WINDOW_MASK) as usize] = self.head[h];
        self.head[h] = abs_pos;
    }

    /// The longest match at `pos` longer than `bar`, following the hash chain from `candidate`; 0 if none.
    fn longest_match(&self, data: &[u8], pos: u32, end: u32, mut candidate: u32, bar: u32) -> (u32, u32) {
        let cur = pos as usize;
        let max_len = MAX_MATCH.min(end - pos);
        let mut best_len = bar;
        if best_len >= max_len {
            return (0, 0);
        }
        let abs_pos = self.bias + pos;
        let min_candidate = if abs_pos > MAX_MATCH_DIST {
            self.bias.max(abs_pos - MAX_MATCH_DIST)
        } else {
            self.bias
        };
        if candidate < min_candidate {
            return (0, 0);
        }
        let nice = self.params.nice.min(max_len);
        let mut chain = self.params.chain;
        if bar >= self.params.good {
            chain >>= 2;
        }
        let scan = load_le32(data, cur);
        let mut found = 0;
        let mut match_dist = 0;
        loop {
            let m = (candidate - self.bias) as usize;
            if data[m + best_len as usize] == data[cur + best_len as usize] && load_le32(data, m) == scan {
                let len = 4 + common_prefix(data, m + 4, cur + 4, max_len - 4);
                if len > best_len {
                    best_len = len;
                    found = len;
                    match_dist = abs_pos - candidate;
                    if len >= nice {
                        break;
                    }
                }
            }
            let next = self.prev[(candidate & WINDOW_MASK) as usize];
            chain -= 1;
            if next >= candidate || next < min_candidate || chain == 0 {
                break;
            }
            candidate = next;
        }
        (found, match_dist)
    }

    fn parse(&mut self, data: &[u8], start: u32, end: u32, last: bool, lazy: bool) {
        // positions that have four bytes of lookahead can be hashed
        let hash_end = end.saturating_sub(3);
        let max_lazy = self.params.lazy;
        let mut pos = start;
        let mut prev_len = 0;
        let mut prev_dist = 0;
        let mut have_prev = false;
        let mut block_start = start;

        while pos < end {
            let mut cur_len = 0;
            let mut cur_dist = 0;
            if pos < hash_end {
                let h = hash(load_le32(data, pos as usize));
                let candidate = self.head[h];
                let abs_pos = self.bias + pos;
                self.prev[(abs_pos & WINDOW_MASK) as usize] = candidate;
                self.head[h] = abs_pos;
                if candidate != 0 && (!lazy || prev_len < max_lazy) {
                    let bar = if lazy && prev_len >= MIN_MATCH {
                        prev_len
                    } else {
                        MIN_MATCH - 1
                    };
                    (cur_len, cur_dist) = self.longest_match(data, pos, end, candidate, bar);
                }
            }
            if !lazy {
                if cur_len >= MIN_MATCH {
                    self.add_match(cur_len, cur_dist);
                    let match_end = pos + cur_len;
                    if cur_len <= max_lazy {
                        for j in pos + 1..match_end.min(hash_end) {
                            self.insert_position(data, j);
                        }
                    }
                    pos = match_end;
                } else {
                    self.add_literal(data[pos as usize]);
                    pos += 1;
                }
            } else if prev_len >= MIN_MATCH && cur_len <= prev_len {
                // the match found at the previous position wins
                self.add_match(prev_len, prev_dist);
                let match_end = pos - 1 + prev_len;
                for j in pos + 1..match_end.min(hash_end) {
                    self.insert_position(data, j);
                }
                pos = match_end;
                prev_len = 0;
                have_prev = false;
            } else {
                if have_prev {
                    self.add_literal(data[pos as usize - 1]);
                }
                have_prev = true;
                prev_len = cur_len;
                prev_dist = cur_dist;
                pos += 1;
            }
            if self.tokens.len() >= MAX_TOKENS {
                // the pending position is not part of this block
                let covered = if lazy && have_prev { pos - 1 } else { pos };
                self.flush_block(&data[block_start as usize..covered as usize], false);
                block_start = covered;
            }
        }
        if lazy && have_prev {
            self.add_literal(data[end as usize - 1]);
        }
        if !self.tokens.is_empty() || last {
            self.flush_block(&data[block_start as usize..end as usize], last);
        }
    }

    fn process(&mut self, data: &[u8], start: u32, end: u32, last: bool) {
        let lazy = !self.params.greedy;
        self.parse(data, start, end, last, lazy);
    }

    fn write_stored(&mut self, mut raw: &[u8], last: bool) {
        loop {
            let chunk = raw.len().min(65535);
            let is_last = last && raw.len() == chunk;
            self.put_and_flush(u64::from(is_last), 3);
            self.align_to_byte();
            let len = chunk as u64;
            self.put_and_flush(len | ((!len & 0xFFFF) << 16), 32);
            self.out.extend_from_slice(&raw[..chunk]);
            raw = &raw[chunk..];
            if raw.is_empty() {
                break;
            }
        }
    }

    fn flush_block(&mut self, raw: &[u8], last: bool) {
        self.litlen_freq[256] = 1;

        let mut dyn_litlen_len = [0u8; NUM_LITLEN_SYMBOLS];
        let mut dyn_dist_len = [0u8; NUM_DIST_SYMBOLS];
        build_code_lengths(&self.litlen_freq, MAX_CODEWORD_LENGTH, &mut dyn_litlen_len);
        build_code_lengths(&self.dist_freq, MAX_CODEWORD_LENGTH, &mut dyn_dist_len);
        let mut num_litlen = NUM_LITLEN_SYMBOLS;
        while num_litlen > 257 && dyn_litlen_len[num_litlen - 1] == 0 {
            num_litlen -= 1;
        }
        let mut num_dist = NUM_DIST_SYMBOLS;
        while num_dist > 1 && dyn_dist_len[num_dist - 1] == 0 {
            num_dist -= 1;
        }

        // run-length encode the code lengths
        let mut rle: Vec<(u8, u8)> = Vec::with_capacity(NUM_LITLEN_SYMBOLS + NUM_DIST_SYMBOLS);
        let mut precode_freq = [0u32; 19];
        for lens in [&dyn_litlen_len[..num_litlen], &dyn_dist_len[..num_dist]] {
            let mut emit = |symbol: u32, extra: u32| {
                rle.push((symbol as u8, extra as u8));
                precode_freq[symbol as usize] += 1;
            };
            let n = lens.len();
            let mut i = 0;
            while i < n {
                let value = u32::from(lens[i]);
                let mut run = 1;
                while i + run < n && u32::from(lens[i + run]) == value {
                    run += 1;
                }
                i += run;
                let mut run = run as u32;
                if value == 0 {
                    while run >= 11 {
                        let r = run.min(138);
                        emit(18, r - 11);
                        run -= r;
                    }
                    if run >= 3 {
                        emit(17, run - 3);
                        run = 0;
                    }
                } else {
                    emit(value, 0);
                    run -= 1;
                    while run >= 3 {
                        let r = run.min(6);
                        emit(16, r - 3);
                        run -= r;
                    }
                }
                for _ in 0..run {
                    emit(value, 0);
                }
            }
        }
        let mut precode_len = [0u8; 19];
        let mut precode_code = [0u16; 19];
        build_code_lengths(&precode_freq, 7, &mut precode_len);
        assign_codes(&precode_len, &mut precode_code);
        let mut num_precode = 19;
        while num_precode > 4 && precode_len[usize::from(PRECODE_ORDER[num_precode - 1])] == 0 {
            num_precode -= 1;
        }

        // choose the cheapest representation
        let mut dynamic_bits: u64 = 3 + 14 + 3 * num_precode as u64;
        for (freq, len) in precode_freq.iter().zip(&precode_len) {
            dynamic_bits += u64::from(*freq) * u64::from(*len);
        }
        dynamic_bits +=
            u64::from(precode_freq[16]) * 2 + u64::from(precode_freq[17]) * 3 + u64::from(precode_freq[18]) * 7;
        let mut fixed_bits: u64 = 3;
        let mut extra_bits: u64 = 0;
        for i in 0..NUM_LITLEN_SYMBOLS {
            let freq = u64::from(self.litlen_freq[i]);
            dynamic_bits += freq * u64::from(dyn_litlen_len[i]);
            fixed_bits += freq * u64::from(CODE_TABLES.fixed_litlen_len[i]);
            if (257..257 + 29).contains(&i) {
                extra_bits += freq * u64::from(LENGTH_EXTRA[i - 257]);
            }
        }
        for i in 0..NUM_DIST_SYMBOLS {
            let freq = u64::from(self.dist_freq[i]);
            dynamic_bits += freq * u64::from(dyn_dist_len[i]);
            fixed_bits += freq * 5;
            extra_bits += freq * u64::from(DIST_EXTRA[i]);
        }
        dynamic_bits += extra_bits;
        fixed_bits += extra_bits;
        let raw_len = raw.len() as u64;
        let stored_bits = if raw_len > 0 {
            (raw_len + 5 * raw_len.div_ceil(65535)) * 8 + 7
        } else {
            u64::MAX
        };

        if stored_bits <= dynamic_bits && stored_bits <= fixed_bits {
            self.write_stored(raw, last);
        } else if fixed_bits <= dynamic_bits {
            self.put_and_flush(u64::from(last) | (1 << 1), 3);
            self.litlen_len = CODE_TABLES.fixed_litlen_len;
            self.litlen_code = CODE_TABLES.fixed_litlen_code;
            self.dist_len = [5; 32];
            self.dist_code = CODE_TABLES.fixed_dist_code;
            self.write_tokens();
        } else {
            self.put_and_flush(u64::from(last) | (2 << 1), 3);
            self.put_and_flush(num_litlen as u64 - 257, 5);
            self.put_and_flush(num_dist as u64 - 1, 5);
            self.put_and_flush(num_precode as u64 - 4, 4);
            for &symbol in &PRECODE_ORDER[..num_precode] {
                self.put_and_flush(u64::from(precode_len[usize::from(symbol)]), 3);
            }
            for &(symbol, extra) in &rle {
                let symbol = usize::from(symbol);
                let mut bits = u32::from(precode_len[symbol]);
                let mut value = u64::from(precode_code[symbol]);
                if symbol >= 16 {
                    let extra_count = match symbol {
                        16 => 2,
                        17 => 3,
                        _ => 7,
                    };
                    value |= u64::from(extra) << bits;
                    bits += extra_count;
                }
                self.put_and_flush(value, bits);
            }
            self.litlen_len[..NUM_LITLEN_SYMBOLS].copy_from_slice(&dyn_litlen_len);
            self.litlen_len[NUM_LITLEN_SYMBOLS..].fill(0);
            assign_codes(&self.litlen_len, &mut self.litlen_code);
            self.dist_len[..NUM_DIST_SYMBOLS].copy_from_slice(&dyn_dist_len);
            self.dist_len[NUM_DIST_SYMBOLS..].fill(0);
            assign_codes(&self.dist_len, &mut self.dist_code);
            self.write_tokens();
        }
        self.tokens.clear();
        self.litlen_freq = [0; NUM_LITLEN_SYMBOLS];
        self.dist_freq = [0; NUM_DIST_SYMBOLS];
    }

    fn write_tokens(&mut self) {
        // combined codeword + extra bits for every match length
        let mut length_codeword = [0u32; MAX_MATCH as usize + 1];
        let mut length_bits = [0u8; MAX_MATCH as usize + 1];
        for len in 3..=MAX_MATCH as usize {
            let slot = usize::from(CODE_TABLES.len_slot[len - 3]);
            let symbol = 257 + slot;
            length_codeword[len] = u32::from(self.litlen_code[symbol])
                | ((len as u32 - u32::from(LENGTH_BASE[slot])) << self.litlen_len[symbol]);
            length_bits[len] = self.litlen_len[symbol] + LENGTH_EXTRA[slot];
        }
        let tokens = std::mem::take(&mut self.tokens);
        for &token in &tokens {
            if token & TOKEN_MATCH != 0 {
                let len = ((token & 0xFF) + 3) as usize;
                let dist = ((token >> 8) & 0x7FFF) + 1;
                self.put(u64::from(length_codeword[len]), u32::from(length_bits[len]));
                let slot = dist_slot(dist) as usize;
                let dist_bits = u32::from(self.dist_len[slot]);
                let dist_value =
                    u64::from(self.dist_code[slot]) | (u64::from(dist - u32::from(DIST_BASE[slot])) << dist_bits);
                self.put(dist_value, dist_bits + u32::from(DIST_EXTRA[slot]));
            } else {
                let symbol = token as usize;
                self.put(u64::from(self.litlen_code[symbol]), u32::from(self.litlen_len[symbol]));
            }
            self.flush_bits();
        }
        self.tokens = tokens;
        // end of block
        self.put_and_flush(u64::from(self.litlen_code[256]), u32::from(self.litlen_len[256]));
    }

    fn stream_process(&mut self, last: bool) {
        let data = std::mem::take(&mut self.input_buf);
        self.process(&data, self.input_history as u32, self.input_fill as u32, last);
        self.input_buf = data;
        if last {
            return;
        }
        // keep the last window of data as history for the next segment
        let keep = self.input_fill.min(WINDOW_SIZE as usize);
        let shift = self.input_fill - keep;
        self.input_buf.copy_within(shift..shift + keep, 0);
        self.bias += shift as u32;
        self.input_fill = keep;
        self.input_history = keep;
        if self.bias >= POSITION_LIMIT {
            self.reset_match_finder();
        }
    }
}

#[cfg(test)]
mod tests;
