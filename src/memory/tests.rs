//! Unit tests for the memory limit. The memory files are temporary files written the way
//! Linux writes them, so the tests run on any system.

use super::{MemoryBudget, MemoryFiles, memory_limit, release_free_memory};
use crate::test_support::memory_files;

const MEGABYTE: usize = 1024 * 1024;
const HOST_WITH_8_GB: &str = "MemTotal:        8388608 kB\nMemFree:          123456 kB\n";

#[test]
fn takes_the_configured_megabytes_whatever_the_system_has() {
    let files = memory_files(["1073741824", ""], HOST_WITH_8_GB);

    assert_eq!(memory_limit(Some(100), &files), Some(100 * MEGABYTE));
    assert_eq!(memory_limit(Some(usize::MAX), &files), Some(usize::MAX));
}

#[test]
fn takes_a_quarter_of_the_container_or_of_the_host_when_none_is_configured() {
    let two_gigabytes = (2048 * MEGABYTE).to_string();
    let sixteen_gigabytes = (16384 * MEGABYTE).to_string();
    // What cgroup v1 reports for a container without a limit.
    let unlimited = "9223372036854771712";
    let cases = [
        // (cgroup v2, cgroup v1, host, megabytes the metrics may take)
        (two_gigabytes.as_str(), "", HOST_WITH_8_GB, 511),
        ("", two_gigabytes.as_str(), HOST_WITH_8_GB, 511),
        ("2147483648\n", "", "", 511),
        ("max\n", "", HOST_WITH_8_GB, 2047),
        ("", unlimited, HOST_WITH_8_GB, 2047),
        (sixteen_gigabytes.as_str(), "", HOST_WITH_8_GB, 2047),
        ("", "", HOST_WITH_8_GB, 2047),
    ];
    for (cgroup_v2, cgroup_v1, host, expected) in cases {
        let files = memory_files([cgroup_v2, cgroup_v1], host);

        let megabytes = memory_limit(None, &files).map(|bytes| bytes / MEGABYTE);

        assert_eq!(
            megabytes,
            Some(expected),
            "cgroup v2: {cgroup_v2:?}, cgroup v1: {cgroup_v1:?}, host: {host:?}"
        );
    }
}

#[test]
fn knows_no_limit_when_none_is_configured_and_the_system_reports_no_memory() {
    for host in ["", "MemFree: 5 kB\n", "MemTotal:\n", "MemTotal: lots kB\n"] {
        let files = memory_files(["max", ""], host);

        assert_eq!(memory_limit(None, &files), None, "host: {host:?}");
    }
}

#[test]
fn reads_the_files_linux_reports_memory_in() {
    let files = MemoryFiles::default();

    let paths = files
        .container_limits
        .map(|path| path.display().to_string());
    assert_eq!(
        paths,
        [
            "/sys/fs/cgroup/memory.max",
            "/sys/fs/cgroup/memory/memory.limit_in_bytes"
        ]
    );
    assert_eq!(files.host_memory.display().to_string(), "/proc/meminfo");
}

#[test]
fn makes_room_for_a_request_until_95_percent_of_the_limit_are_taken() {
    let memory = MemoryBudget::new(Some(100 * MEGABYTE));

    assert!(memory.reserve(94 * MEGABYTE).is_ok());
    assert!(memory.reserve(MEGABYTE).is_ok(), "94% are taken");
    assert!(memory.reserve(MEGABYTE).is_err(), "95% are taken");
    assert!(memory.reserve(0).is_err(), "however little is asked for");
    memory.release(MEGABYTE);
    assert!(memory.reserve(7 * MEGABYTE).is_err(), "101% of the limit");
    assert!(memory.reserve(6 * MEGABYTE).is_ok(), "100% of the limit");
}

#[test]
fn counts_the_requests_it_refused_since_it_was_last_asked() {
    let memory = MemoryBudget::new(Some(100));
    assert_eq!(memory.take_refused_requests(), 0);

    assert!(memory.reserve(100).is_ok());
    for _ in 0..3 {
        assert!(memory.reserve(1).is_err());
    }

    assert_eq!(memory.take_refused_requests(), 3);
    assert_eq!(memory.take_refused_requests(), 0);
}

#[test]
fn counts_what_is_held_without_asking_against_the_limit() {
    let memory = MemoryBudget::new(Some(100));

    memory.hold(94);
    assert!(memory.reserve(0).is_ok(), "94% are taken");
    memory.hold(1);
    assert!(memory.reserve(0).is_err(), "95% are taken");
    memory.hold(100);
    memory.release(195);

    assert!(memory.reserve(100).is_ok(), "nothing is taken");
}

#[test]
fn makes_room_for_any_request_without_a_limit() {
    let memory = MemoryBudget::new(None);

    memory.hold(usize::MAX / 4);

    assert!(memory.reserve(usize::MAX / 4).is_ok());
}

#[test]
fn keeps_what_is_allocated_intact_when_it_releases_free_memory() {
    let kept = vec![7_u8; 4 * MEGABYTE];
    drop(vec![1_u8; 4 * MEGABYTE]);

    release_free_memory();

    assert!(kept.iter().all(|byte| *byte == 7));
}
