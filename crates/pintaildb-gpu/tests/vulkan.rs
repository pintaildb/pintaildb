//! The Vulkan kernels against the CPU's answers, on every Vulkan device of the machine (a GPU, lavapipe). A machine
//! without Vulkan has nothing to test, and passes.
#![cfg(not(target_os = "macos"))]

use pintaildb_gpu::bitpack::{BLOCK_SLOT, Blocks, GroupRef};
use pintaildb_gpu::page_aligned;
use pintaildb_gpu::vulkan::{Arg, Device, Info, Step, devices};

/// Held while a test has a device: NVIDIA's driver takes about 2.6 GB to compile one kernel, and the tests run at the
/// same time.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn each_device(test: impl Fn(&mut Device)) {
    // a test that failed must not fail the others
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let found: Vec<Info> = devices().into_iter().filter(|d| d.host_import.is_some()).collect();
    if found.is_empty() {
        eprintln!("no Vulkan device that imports memory: nothing to test");
    }
    for info in found {
        eprintln!("{} ({}, {})", info.name, info.device_type, info.driver);
        let mut device = Device::open(info.index).unwrap();
        test(&mut device);
    }
}

/// SUM of bit-packed blocks, all in one region imported once.
fn gpu_sum(device: &mut Device, blocks: &Blocks) -> i64 {
    let region = device.wrap(blocks.region()).unwrap();
    let mut groups = device.shared(blocks.groups.len() * size_of::<GroupRef>()).unwrap();
    for (to, from) in groups.as_mut_slice::<GroupRef>().iter_mut().zip(&blocks.groups) {
        *to = GroupRef {
            block: 0,
            offset: from.offset + from.block * BLOCK_SLOT as u32,
            ..*from
        };
    }
    let workgroups = 64;
    let mut partial = device.shared(workgroups * 8).unwrap();
    let step = Step {
        kernel: "sum_bitpacked",
        args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
        params: [0, 0, 0, blocks.groups.len() as u32],
        workgroups: workgroups as u32,
    };
    device.run(&[step], &[&region, &groups], &mut [&mut partial]).unwrap();
    partial
        .as_slice::<u64>()
        .iter()
        .map(|&x| x as i64)
        .fold(0i64, i64::wrapping_add)
}

#[test]
fn bitpacked_sums_match_the_cpu() {
    each_device(|device| {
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
            assert_eq!(gpu_sum(device, &blocks), expected, "{} values", values.len());
        }
    });
}

#[test]
fn flat_sum_and_group_by_read_imported_memory() {
    each_device(|device| {
        let n = 3_000_000;
        let (mut v_vec, v_off, v_len) = page_aligned::<i32>(n);
        let (mut k_vec, k_off, k_len) = page_aligned::<i32>(n);
        for i in 0..n {
            v_vec[v_off + i] = (i % 100) as i32;
            k_vec[k_off + i] = ((i * 7919) % 8000) as i32;
        }
        let (v, k) = (&v_vec[v_off..v_off + v_len], &k_vec[k_off..k_off + k_len]);
        let (v_buf, k_buf) = (device.wrap(v).unwrap(), device.wrap(k).unwrap());

        let workgroups = 256;
        let mut partial = device.shared(workgroups * 4).unwrap();
        let step = Step {
            kernel: "sum_i32",
            args: vec![Arg::Read(0), Arg::Write(0)],
            params: [n as u32, 0, 0, 0],
            workgroups: workgroups as u32,
        };
        device.run(&[step], &[&v_buf], &mut [&mut partial]).unwrap();
        let expected: u64 = v[..n].iter().map(|&x| x as u64).sum();
        assert_eq!(
            partial.as_slice::<u32>().iter().map(|&x| u64::from(x)).sum::<u64>(),
            expected
        );

        let mut want = vec![0u64; 8000];
        for i in 0..n {
            want[k[i] as usize] += v[i] as u64;
        }
        let (groups, ntg) = (8000u32, 64u32);
        let mut tables = device.shared(ntg as usize * groups as usize * 4).unwrap();
        let mut out = device.shared(groups as usize * 8).unwrap();
        let steps = [
            Step {
                kernel: "group_local",
                args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
                params: [n as u32, groups, 0, 0],
                workgroups: ntg,
            },
            Step {
                kernel: "group_merge",
                args: vec![Arg::Write(0), Arg::Write(1)],
                params: [n as u32, groups, ntg, 0],
                workgroups: groups.div_ceil(256),
            },
        ];
        device
            .run(&steps, &[&k_buf, &v_buf], &mut [&mut tables, &mut out])
            .unwrap();
        assert_eq!(out.as_slice::<u64>(), &want[..]);

        let mut table = device.shared(groups as usize * 4).unwrap();
        let steps = [
            Step {
                kernel: "clear_u32",
                args: vec![Arg::Write(0)],
                params: [0, groups, 0, 0],
                workgroups: groups.div_ceil(256),
            },
            Step {
                kernel: "group_global",
                args: vec![Arg::Read(0), Arg::Read(1), Arg::Write(0)],
                params: [n as u32, groups, 0, 0],
                workgroups: 256,
            },
        ];
        device.run(&steps, &[&k_buf, &v_buf], &mut [&mut table]).unwrap();
        let got: Vec<u64> = table.as_slice::<u32>().iter().map(|&x| u64::from(x)).collect();
        assert_eq!(got, want);
    });
}

#[test]
fn memory_not_on_a_page_is_refused() {
    each_device(|device| {
        let (vec, offset, len) = page_aligned::<u32>(8192);
        assert!(device.wrap(&vec[offset + 1..offset + len]).is_err());
        assert!(device.wrap(&vec[offset..offset + len - 1]).is_err());
        assert!(device.wrap(&vec[offset..offset + len]).is_ok());
    });
}
