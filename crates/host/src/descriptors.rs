//! Startup descriptor capacity, before actors or provider workers are started.
use std::io;

/// Raises only the soft open-file limit, leaving the hard limit untouched.
pub fn raise_limit() -> io::Result<()> {
    let mut limit = current()?;
    let target = target(limit.rlim_cur, limit.rlim_max, ceiling());
    if target == limit.rlim_cur {
        return Ok(());
    }
    limit.rlim_cur = target;
    // SAFETY: limit is initialized and readable for the duration of setrlimit.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reads this process's limit without changing process state.
fn current() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is writable and getrlimit initializes both fields on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit)
}

/// Darwin rejects values above OPEN_MAX (sys/syslimits.h), even for an infinite hard limit.
fn ceiling() -> libc::rlim_t {
    #[cfg(target_os = "macos")]
    {
        10_240
    }
    #[cfg(not(target_os = "macos"))]
    {
        libc::RLIM_INFINITY
    }
}

/// A platform cap must never lower an already higher inherited soft limit.
fn target(soft: libc::rlim_t, hard: libc::rlim_t, cap: libc::rlim_t) -> libc::rlim_t {
    soft.max(hard.min(cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real startup operation never lowers either process limit.
    #[test]
    fn raising_never_lowers_the_process_limit() {
        let before = current().unwrap();
        raise_limit().unwrap();
        let after = current().unwrap();
        assert!(after.rlim_cur >= before.rlim_cur);
        assert_eq!(after.rlim_max, before.rlim_max);
        assert_eq!(
            after.rlim_cur,
            target(before.rlim_cur, before.rlim_max, ceiling())
        );
    }

    /// Low hard limits, infinity and an inherited limit above the macOS cap are all monotone.
    #[test]
    fn targets_respect_hard_limit_and_platform_cap_without_lowering() {
        assert_eq!(target(256, 1024, 10_240), 1024);
        assert_eq!(target(256, libc::RLIM_INFINITY, 10_240), 10_240);
        assert_eq!(target(20_000, 30_000, 10_240), 20_000);
        assert_eq!(target(256, 4096, libc::RLIM_INFINITY), 4096);
        assert_eq!(target(4096, 4096, libc::RLIM_INFINITY), 4096);
    }
}
