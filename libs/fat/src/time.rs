//! FAT's date and time fields and Unix seconds (FAT keeps local time without a zone: UTC
//! here, as Linux's `tz=UTC`).

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Civil date for days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// FAT (date, time, tenths-of-two-seconds part) for Unix seconds; clamped to 1980..2107.
pub fn to_fat(unix: u64) -> (u16, u16, u8) {
    let min = days_from_civil(1980, 1, 1) as u64 * 86400;
    let max = (days_from_civil(2108, 1, 1) as u64 * 86400) - 2;
    let t = unix.clamp(min, max);
    let (y, m, d) = civil_from_days((t / 86400) as i64);
    let s = t % 86400;
    let date = (((y - 1980) as u16) << 9) | ((m as u16) << 5) | d as u16;
    let time =
        (((s / 3600) as u16) << 11) | ((((s / 60) % 60) as u16) << 5) | ((s % 60) / 2) as u16;
    let tenth = ((s % 2) * 100) as u8;
    (date, time, tenth)
}

/// Unix seconds for FAT date and time (an invalid date reads as 1980-01-01).
pub fn from_fat(date: u16, time: u16, tenth: u8) -> u64 {
    let y = 1980 + (date >> 9) as i64;
    let m = ((date >> 5) & 15) as u32;
    let d = (date & 31) as u32;
    if !(1..=12).contains(&m) || d == 0 {
        return days_from_civil(1980, 1, 1) as u64 * 86400;
    }
    let days = days_from_civil(y, m, d) as u64;
    let h = (time >> 11) as u64;
    let mi = ((time >> 5) & 63) as u64;
    let s = ((time & 31) * 2) as u64 + (tenth as u64 / 100).min(1);
    days * 86400 + h.min(23) * 3600 + mi.min(59) * 60 + s.min(59)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        // 2026-12-13 17:45:31 UTC.
        let t = days_from_civil(2026, 12, 13) as u64 * 86400 + 17 * 3600 + 45 * 60 + 31;
        let (d, tm, tenth) = to_fat(t);
        assert_eq!(d, (46 << 9) | (12 << 5) | 13);
        assert_eq!(tm, (17 << 11) | (45 << 5) | 15);
        assert_eq!(tenth, 100);
        assert_eq!(from_fat(d, tm, tenth), t);
        assert_eq!(civil_from_days(days_from_civil(2000, 2, 29)), (2000, 2, 29));
    }
}
