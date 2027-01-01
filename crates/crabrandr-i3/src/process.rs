//! When a process started, from `/proc`. i3 keeps that time over a restart in place.

use std::{fs, time::Duration};

/// The start of process `id` in clock ticks since the boot; `None` where the system does not
/// tell.
pub(crate) fn started(id: u32) -> Option<u64> {
    start_time(&fs::read_to_string(format!("/proc/{id}/stat")).ok()?)
}

/// How long ago process `id` started.
pub(crate) fn age(id: u32) -> Option<Duration> {
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let uptime: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    let started = started(id)? as f64 / rustix::param::clock_ticks_per_second() as f64;
    Duration::try_from_secs_f64((uptime - started).max(0.0)).ok()
}

/// Field 22 of `/proc/<pid>/stat`. The second field, the name in parentheses, may itself hold
/// spaces and parentheses, so the fields are counted from its end.
fn start_time(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_time_is_found_behind_any_name() {
        for name in ["i3", "a b", "odd) R 1 (x"] {
            let stat = format!(
                "4242 ({name}) S 1 4242 4242 0 -1 4194560 2000 0 0 0 12 5 0 0 20 0 1 0 987654 \
                 1000 200 18446744073709551615 1 1 0 0 0 0 0 4096 0 0 0 0 17 3 0 0 0 0 0\n"
            );
            assert_eq!(start_time(&stat), Some(987_654), "{name}");
        }
        assert_eq!(start_time(""), None);
        assert_eq!(start_time("1 (i3) S 1"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_is_young_and_keeps_its_start() {
        let id = std::process::id();
        assert!(started(id).is_some());
        assert_eq!(started(id), started(id));
        assert!(age(id).unwrap() < Duration::from_secs(3600));
        assert_eq!(started(u32::MAX), None);
    }
}
