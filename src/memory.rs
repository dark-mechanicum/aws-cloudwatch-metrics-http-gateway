//! The memory the gateway may use for metrics: how much that is, who holds how much of it,
//! and giving it back to the system once it is free.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The share of the memory of the container or the host, in percent, that buffered metrics
/// may take when no limit is configured. The rest is for what the limit does not count: the
/// requests that are being read, and memory that is free but scattered between metrics. In
/// a container of 256 MB, where this share is 64 MB, the process was measured to peak at
/// 150 MB while 32 clients kept sending requests of one megabyte. A share of 76 MB took it
/// to 240 MB.
const DEFAULT_SHARE_PERCENT: usize = 25;

/// The share of the memory limit, in percent, from which every request is refused. Below it
/// a request is only refused when it would not fit.
const REFUSAL_PERCENT: usize = 95;

/// The share of the memory limit, in percent, that may have been freed before the memory
/// goes back to the system. Parsing a request leaves many times its size behind, on every
/// thread that parses, and that must stay small next to the limit.
const RELEASE_PERCENT: usize = 25;

const BYTES_PER_KILOBYTE: usize = 1024;
const BYTES_PER_MEGABYTE: usize = 1024 * 1024;

/// The files Linux reports memory in. Other systems have none of them, and then no limit is
/// known unless one is configured.
pub struct MemoryFiles {
    /// Hold the memory limit of the container in bytes, for cgroup v2 and for cgroup v1. A
    /// container without a limit has `max` or a number far beyond the memory of the host.
    pub container_limits: [PathBuf; 2],
    /// Holds the memory of the host, as a `MemTotal:` line in kilobytes.
    pub host_memory: PathBuf,
}

impl Default for MemoryFiles {
    fn default() -> Self {
        Self {
            container_limits: [
                "/sys/fs/cgroup/memory.max".into(),
                "/sys/fs/cgroup/memory/memory.limit_in_bytes".into(),
            ],
            host_memory: "/proc/meminfo".into(),
        }
    }
}

impl MemoryFiles {
    /// The memory this process can get: what its container is limited to, and never more
    /// than the host has.
    fn available_bytes(&self) -> Option<usize> {
        let container_limits = self.container_limits.iter().filter_map(|file| {
            let limit = fs::read_to_string(file).ok()?;
            limit.trim().parse::<usize>().ok()
        });
        let host_memory = fs::read_to_string(&self.host_memory)
            .ok()
            .and_then(|meminfo| total_bytes(&meminfo));
        container_limits.chain(host_memory).min()
    }
}

/// The bytes buffered metrics may take: `configured_megabytes`, or a share of the memory of
/// the container or the host. `None` when nothing is configured and the system reports no
/// memory, which leaves the buffer without a limit.
pub fn memory_limit(configured_megabytes: Option<usize>, files: &MemoryFiles) -> Option<usize> {
    configured_megabytes
        .map(|megabytes| megabytes.saturating_mul(BYTES_PER_MEGABYTE))
        .or_else(|| Some(files.available_bytes()? / 100 * DEFAULT_SHARE_PERCENT))
}

/// The value of the `MemTotal:` line of `/proc/meminfo`, which is in kilobytes.
fn total_bytes(meminfo: &str) -> Option<usize> {
    let total = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kilobytes: usize = total.split_whitespace().next()?.parse().ok()?;
    Some(kilobytes.saturating_mul(BYTES_PER_KILOBYTE))
}

/// The memory limit has no room left for what it was asked to make room for.
#[derive(Debug)]
pub struct MemoryFull;

/// Keeps count of the memory that metrics take, from the request that is being parsed to the
/// upload to CloudWatch, and holds it under a limit.
///
/// Sizes are estimates of what the metrics take. The memory of the process is not measured:
/// it only shrinks some time after the metrics are gone, so a limit on it would keep
/// refusing requests long after there is room for them.
pub struct MemoryBudget {
    /// `None` leaves the memory without a limit.
    limit: Option<usize>,
    held_bytes: AtomicUsize,
    /// What has been released since the memory last went back to the system.
    freed_bytes: AtomicUsize,
    /// How many requests have been refused since they were last reported.
    refused_requests: AtomicUsize,
}

impl MemoryBudget {
    pub fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            held_bytes: AtomicUsize::new(0),
            freed_bytes: AtomicUsize::new(0),
            refused_requests: AtomicUsize::new(0),
        }
    }

    /// Sets `bytes` aside, for a request that is about to be parsed. Refuses when most of the
    /// limit is taken already, or when `bytes` more would go beyond it. Requests that arrive
    /// together are counted one after the other, so they cannot overrun the limit between them.
    pub fn reserve(&self, bytes: usize) -> Result<(), MemoryFull> {
        let held_before = self.held_bytes.fetch_add(bytes, Ordering::Relaxed);
        let full = self.limit.is_some_and(|limit| {
            held_before >= limit / 100 * REFUSAL_PERCENT || held_before + bytes > limit
        });
        if full {
            self.held_bytes.fetch_sub(bytes, Ordering::Relaxed);
            self.refused_requests.fetch_add(1, Ordering::Relaxed);
            return Err(MemoryFull);
        }
        Ok(())
    }

    /// How many requests have been refused since this was last asked. Reported as a number
    /// now and then: under load a line per refusal, or per change, would flood the log.
    pub fn take_refused_requests(&self) -> usize {
        self.refused_requests.swap(0, Ordering::Relaxed)
    }

    /// Counts `bytes` as taken without asking, for the metrics of a request that had room
    /// set aside while it was parsed.
    pub fn hold(&self, bytes: usize) {
        self.held_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Counts `bytes` as free again. Once enough has been freed, the memory goes back to the
    /// system at once instead of at the next regular release.
    pub fn release(&self, bytes: usize) {
        self.held_bytes.fetch_sub(bytes, Ordering::Relaxed);
        let freed_bytes = self.freed_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if self
            .limit
            .is_some_and(|limit| freed_bytes >= limit / 100 * RELEASE_PERCENT)
        {
            self.freed_bytes.store(0, Ordering::Relaxed);
            release_free_memory();
        }
    }
}

/// Gives the memory that freed metrics have left behind back to the system.
///
/// glibc keeps freed memory for later use, separately for every thread. After a burst the
/// process would stay at its largest size, and grow further with every burst that other
/// threads handle: five times the memory limit was measured after twenty bursts.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn release_free_memory() {
    unsafe extern "C" {
        /// Has no preconditions and may be called from any thread, see `malloc_trim(3)`.
        safe fn malloc_trim(pad: usize) -> i32;
    }
    malloc_trim(0);
}

/// Other allocators give freed memory back on their own, or offer no way to ask for it.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn release_free_memory() {}

#[cfg(test)]
mod tests;
