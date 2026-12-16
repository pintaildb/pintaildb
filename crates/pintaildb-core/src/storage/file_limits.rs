// Ported from cpp-baseline/src/common/file_system.cpp (`FileSystem::GetFileDescriptorLimit`,
// `GetFileDescriptorShare`) @ rust-port-baseline
//
//! How many files the process may hold open.

/// `FileSystem::GetFileDescriptorLimit`: the soft limit of open files of the process, if it has a finite one.
#[cfg(unix)]
pub fn file_descriptor_limit() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` only writes the `rlimit` it is given, which is a valid, exclusively borrowed value.
    let status = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    if status != 0 || limit.rlim_cur == libc::RLIM_INFINITY {
        return None;
    }
    Some(limit.rlim_cur).filter(|&limit| limit < u64::MAX)
}

#[cfg(not(unix))]
pub fn file_descriptor_limit() -> Option<u64> {
    None
}

/// `FileSystem::GetFileDescriptorShare`: an eighth of the limit, as files keep their descriptors until their readers
/// close.
pub fn file_descriptor_share(limit: u64) -> u64 {
    (limit / 8).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_share_is_an_eighth_and_at_least_one() {
        assert_eq!(file_descriptor_share(256), 32);
        assert_eq!(file_descriptor_share(3), 1);
    }

    #[test]
    fn a_unix_process_has_a_limit_or_none() {
        if let Some(limit) = file_descriptor_limit() {
            assert!(limit > 0);
        }
    }
}
