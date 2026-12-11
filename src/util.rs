//! Small formatting helpers (no external date/size crates).

/// Human-readable byte size, e.g. `12.3 KB`.
pub fn fmt_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{} B", n);
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, UNITS[i])
}

/// Format a Unix timestamp (seconds) as `YYYY-MM-DD HH:MM` in UTC.
///
/// Uses the civil-from-days algorithm (Howard Hinnant) so we do not need a
/// date crate.
pub fn fmt_time(unix: i64) -> String {
    if unix <= 0 {
        return "-".to_string();
    }
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Format a Unix timestamp in the process's local time zone.
pub fn fmt_local_time(unix: i64) -> String {
    let time = unix as libc::time_t;
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // localtime_r writes to caller-owned storage and is safe to use
    // concurrently. It returns null for out-of-range timestamps.
    let local = unsafe {
        if libc::localtime_r(&time, local.as_mut_ptr()).is_null() {
            return unix.to_string();
        }
        local.assume_init()
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        i64::from(local.tm_year) + 1900,
        local.tm_mon + 1,
        local.tm_mday,
        local.tm_hour,
        local.tm_min,
        local.tm_sec,
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_known_values() {
        // 1700000000 = 2023-11-14 22:13:20 UTC
        assert_eq!(fmt_time(1_700_000_000), "2023-11-14 22:13");
        // 946684800 = 2000-01-01 00:00:00 UTC
        assert_eq!(fmt_time(946_684_800), "2000-01-01 00:00");
        assert_eq!(fmt_time(0), "-");
    }

    #[test]
    fn size_values() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1023), "1023 B");
        assert_eq!(fmt_size(1024), "1.0 KB");
        assert_eq!(fmt_size(1_500_000), "1.4 MB");
    }
}
