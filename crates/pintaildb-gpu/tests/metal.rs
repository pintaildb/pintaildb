//! The Metal kernels against the CPU's answers. macOS only; the machine needs a GPU.
#![cfg(target_os = "macos")]

use pintaildb_gpu::bitpack::{Blocks, GroupRef};
use pintaildb_gpu::metal::{Arg, Device, GpuBuffer, Grid, Step};
use pintaildb_gpu::page_aligned;

fn device() -> Device {
    Device::open().expect("a Metal device")
}

/// SUM of bit-packed blocks on the GPU, read where they are.
fn gpu_sum(device: &Device, blocks: &Blocks) -> i64 {
    let wrapped: Vec<_> = (0..blocks.count())
        .map(|i| device.wrap(blocks.block(i)).unwrap())
        .collect();
    let mut table = device.shared(wrapped.len() * 8).unwrap();
    for (slot, block) in table.as_mut_slice::<u64>().iter_mut().zip(&wrapped) {
        *slot = block.gpu_address();
    }
    let mut groups = device.shared(blocks.groups.len() * size_of::<GroupRef>()).unwrap();
    groups.as_mut_slice::<GroupRef>().copy_from_slice(&blocks.groups);
    let threadgroups = 64;
    let mut partial = device.shared(threadgroups * 8).unwrap();
    let resident: Vec<&dyn GpuBuffer> = wrapped.iter().map(|w| w as &dyn GpuBuffer).collect();
    let step = Step {
        kernel: "sum_bitpacked",
        args: vec![
            Arg::Read(0),
            Arg::Read(1),
            Arg::Write(0),
            Arg::u32(blocks.groups.len() as u32),
        ],
        grid: Grid {
            threadgroups,
            threads: 256,
        },
    };
    device
        .run(&[step], &[&table, &groups], &mut [&mut partial], &resident)
        .unwrap();
    partial.as_slice::<i64>().iter().sum()
}

#[test]
fn bitpacked_sums_match_the_cpu() {
    let device = device();
    let cases: Vec<Vec<i32>> = vec![
        vec![5; 3000],
        (0..1_000_003i64).map(|i| ((i * 104_729 + 13) % 100) as i32).collect(),
        (0..300_001i64)
            .map(|i| ((i * 7919) % 1_000_000 - 500_000) as i32)
            .collect(),
        [i32::MIN, i32::MAX, -1, 0, 1].repeat(20_000),
        (0..70_000i64).map(|i| (i * 2_654_435_761 % (1 << 31)) as i32).collect(),
    ];
    for values in cases {
        let blocks = Blocks::new(&values).unwrap();
        let expected: i64 = values.iter().map(|&v| i64::from(v)).sum();
        assert_eq!(blocks.sum(4).unwrap(), expected);
        assert_eq!(gpu_sum(&device, &blocks), expected, "{} values", values.len());
    }
}

#[test]
fn flat_sum_reads_wrapped_memory() {
    let device = device();
    let n = 3_000_000;
    let (mut vec, offset, len) = page_aligned::<i32>(n);
    for (i, v) in vec[offset..offset + n].iter_mut().enumerate() {
        *v = (i % 100) as i32;
    }
    let values = &vec[offset..offset + len];
    let wrapped = device.wrap(values).unwrap();
    let threadgroups = 64;
    let mut partial = device.shared(threadgroups * 8).unwrap();
    let step = Step {
        kernel: "sum_i32",
        args: vec![Arg::Read(0), Arg::Write(0), Arg::u32(n as u32)],
        grid: Grid {
            threadgroups,
            threads: 1024,
        },
    };
    device.run(&[step], &[&wrapped], &mut [&mut partial], &[]).unwrap();
    let expected: u64 = values[..n].iter().map(|&v| v as u64).sum();
    assert_eq!(partial.as_slice::<u64>().iter().sum::<u64>(), expected);
}

#[test]
fn memory_not_on_a_page_is_refused() {
    let device = device();
    let (vec, offset, len) = page_aligned::<u32>(8192);
    assert!(device.wrap(&vec[offset + 1..offset + len]).is_err());
    assert!(device.wrap(&vec[offset..offset + len - 1]).is_err());
    assert!(device.wrap(&vec[offset..offset + len]).is_ok());
}
