//! The encoder against the C++ baseline's (C++ main `b7012bb2ec9`): each case is the length and FNV-1a hash
//! of what the C++ `DeflateCompressor` gives for the input, one-shot (`Compress`) or streamed (`Write` in 256 KiB
//! pieces, then `Finish`, as `GZipStreamWrapper` does).

use super::{DeflateCompressor, build_code_lengths};

/// (input, mode, level, compressed length, FNV-1a of the compressed bytes, the bytes in hex if short)
const CASES: &[(&str, &str, i32, usize, u64, &str)] = &[
    ("empty", "oneshot", 6, 2, 0x0835ee07b4ee5316, "0300"),
    ("empty", "stream", 6, 2, 0x0835ee07b4ee5316, "0300"),
    ("foo", "oneshot", 6, 5, 0xb3d8316f0ac442cb, "4bcbcf0700"),
    ("foo", "stream", 6, 5, 0xb3d8316f0ac442cb, "4bcbcf0700"),
    ("ab_newline", "oneshot", 6, 5, 0x8704dac43bbfc7a2, "4b4ce20200"),
    ("ab_newline", "stream", 6, 5, 0x8704dac43bbfc7a2, "4b4ce20200"),
    ("abc_100", "oneshot", 6, 9, 0x27d0171b91b22fd5, "4b4c4a1e4544222e00"),
    ("abc_100", "stream", 6, 9, 0x27d0171b91b22fd5, "4b4c4a1e4544222e00"),
    ("a_30", "oneshot", 6, 4, 0x8f0b9adc98a7d749, "4bc40b00"),
    ("a_30", "stream", 6, 4, 0x8f0b9adc98a7d749, "4bc40b00"),
    ("text_1000", "oneshot", 6, 284, 0x2df2908b18dbd2a4, ""),
    ("text_1000", "stream", 6, 284, 0x2df2908b18dbd2a4, ""),
    ("text_70000", "oneshot", 6, 12388, 0xbd4b141d08c4d9c6, ""),
    ("text_70000", "stream", 6, 12388, 0xbd4b141d08c4d9c6, ""),
    ("text_300000", "oneshot", 1, 70634, 0xc7d6fcd01b4f693c, ""),
    ("text_300000", "oneshot", 6, 52308, 0x28eac55b541adb9a, ""),
    ("text_300000", "oneshot", 9, 47994, 0x47f49c235f398498, ""),
    ("text_300000", "stream", 1, 70678, 0xf86fd1fb0a7902bd, ""),
    ("text_300000", "stream", 6, 52341, 0xbf6fd011c3c87a32, ""),
    ("text_300000", "stream", 9, 48020, 0x8c8a5c0f9328e812, ""),
    ("text_1000000", "oneshot", 6, 173372, 0xefb468eb1412ad8a, ""),
    ("text_1000000", "stream", 6, 173406, 0x98a5bc8e8fe3f987, ""),
    ("random_100000", "oneshot", 6, 100020, 0x95c0b7f9ea09a5fb, ""),
    ("random_100000", "stream", 6, 100020, 0x95c0b7f9ea09a5fb, ""),
    ("zeros_5000000", "oneshot", 6, 4861, 0x5e97a261eec379c1, ""),
    ("zeros_5000000", "stream", 6, 5144, 0x90f2197d26625491, ""),
    ("csv_2000000", "oneshot", 1, 499018, 0x731c91fc77527659, ""),
    ("csv_2000000", "oneshot", 6, 461117, 0x2a0fa621e2be3a77, ""),
    ("csv_2000000", "oneshot", 9, 453081, 0x6ca86564c34d9727, ""),
    ("csv_2000000", "stream", 1, 499228, 0xafe9a6e1773af3b7, ""),
    ("csv_2000000", "stream", 6, 461298, 0x6d0a6d9f5f324801, ""),
    ("csv_2000000", "stream", 9, 453256, 0xd26e1f3ed1698241, ""),
];

fn next(x: &mut u64) -> u64 {
    *x = x
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *x
}

fn lcg_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..n).map(|_| (next(&mut x) >> 56) as u8).collect()
}

const WORDS: [&[u8]; 16] = [
    b"the", b"quick", b"brown", b"fox", b"jumps", b"over", b"lazy", b"dog", b"lorem", b"ipsum", b"dolor", b"sit",
    b"amet", b"pintail", b"duck", b"\n",
];

fn text(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(n + 16);
    while out.len() < n {
        out.extend_from_slice(WORDS[((next(&mut x) >> 60) & 15) as usize]);
        out.push(b' ');
    }
    out.truncate(n);
    out
}

fn csv(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(n + 128);
    let mut row = 0u64;
    while out.len() < n {
        let x = next(&mut x);
        out.extend_from_slice(
            format!(
                "{row}|{}|{}|{}.{:02}|N|O|1996-{:02}-{:02}|DELIVER IN PERSON|TRUCK|comment {}\n",
                (x >> 40) % 200_000,
                (x >> 20) % 10_000,
                (x >> 8) % 100_000,
                x % 100,
                1 + (x >> 33) % 12,
                1 + (x >> 37) % 28,
                (x >> 50) % 97
            )
            .as_bytes(),
        );
        row += 1;
    }
    out.truncate(n);
    out
}

fn input(name: &str) -> Vec<u8> {
    match name {
        "empty" => Vec::new(),
        "foo" => b"foo".to_vec(),
        "ab_newline" => b"ab\n".to_vec(),
        "abc_100" => {
            let mut data = b"abc".repeat(100);
            data.push(b'\n');
            data
        }
        "a_30" => b"a".repeat(30),
        "text_1000" => text(1000, 1),
        "text_70000" => text(70_000, 2),
        "text_300000" => text(300_000, 3),
        "text_1000000" => text(1_000_000, 4),
        "random_100000" => lcg_bytes(100_000, 5),
        "zeros_5000000" => vec![0; 5_000_000],
        "csv_2000000" => csv(2_000_000, 6),
        _ => unreachable!("{name}"),
    }
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Streams `data` in pieces of `piece` bytes, taking the output after each.
fn stream(data: &[u8], level: i32, piece: usize) -> Vec<u8> {
    let mut compressor = DeflateCompressor::new(level);
    let mut out = Vec::new();
    for chunk in data.chunks(piece) {
        compressor.write(chunk);
        out.extend_from_slice(compressor.output());
        compressor.clear_output();
    }
    compressor.finish();
    out.extend_from_slice(compressor.output());
    out
}

fn inflate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::inflate::decompress_to_vec(data).expect("valid deflate")
}

// Megabytes compressed a byte at a time: Miri took hours over it, and CI stopped the job. The encoder has no unsafe
// code, so Miri would check nothing of it here.
#[cfg_attr(miri, ignore)]
#[test]
fn output_is_the_cpp_encoders() {
    for &(name, mode, level, len, hash, small) in CASES {
        let data = input(name);
        let out = match mode {
            "oneshot" => DeflateCompressor::new(level).compress(&data),
            _ => stream(&data, level, 1 << 18),
        };
        let case = format!("{name} {mode} level {level}");
        if !small.is_empty() {
            assert_eq!(hex(&out), small, "{case}");
        }
        assert_eq!((out.len(), fnv(&out)), (len, hash), "{case}");
        assert_eq!(inflate(&out), data, "{case}: round trip");
    }
}

// Megabytes compressed a byte at a time: Miri took hours over it, and CI stopped the job. The encoder has no unsafe
// code, so Miri would check nothing of it here.
#[cfg_attr(miri, ignore)]
#[test]
fn streamed_output_does_not_depend_on_the_pieces() {
    let data = text(700_000, 7);
    let whole = stream(&data, 6, data.len());
    for piece in [1, 7, 4096, 65_536, 300_000] {
        assert_eq!(stream(&data, 6, piece), whole, "pieces of {piece}");
    }
    assert_eq!(inflate(&whole), data);
}

#[test]
fn code_lengths_are_limited_and_complete() {
    // Fibonacci frequencies make the deepest unlimited tree
    let mut freq = vec![0u32; 286];
    let (mut a, mut b) = (1u32, 1u32);
    for f in freq.iter_mut().take(30) {
        *f = a;
        (a, b) = (b, a + b);
    }
    let mut lens = vec![0u8; 286];
    build_code_lengths(&freq, 15, &mut lens);
    assert!(lens.iter().all(|l| *l <= 15));
    let kraft: f64 = lens
        .iter()
        .filter(|l| **l > 0)
        .map(|l| 0.5f64.powi(i32::from(*l)))
        .sum();
    assert!((kraft - 1.0).abs() < 1e-12, "Kraft sum {kraft}");
    // one symbol still gets a complete code of two
    let mut one = vec![0u32; 19];
    one[5] = 3;
    let mut lens = vec![0u8; 19];
    build_code_lengths(&one, 7, &mut lens);
    assert_eq!((lens[0], lens[5]), (1, 1));
}
