//! The DS1307 / DS3231 real-time clock chips' time registers (I2C address 0x68, registers
//! 0x00..=0x06: seconds, minutes, hours, weekday, date, month, year, in BCD) and the calendar
//! between them and Unix time (UTC). Pure, host-tested (`cargo test -p rtc`).

#![no_std]

/// The chips' I2C address.
pub const ADDR: u8 = 0x68;
/// Seconds register: on a DS1307 bit 7 halts the clock (CH); on a DS3231 the status register
/// (0x0f) bit 7 says the oscillator stopped (OSF).
pub const DS1307_CH: u8 = 0x80;
pub const DS3231_STATUS: u8 = 0x0f;
pub const DS3231_OSF: u8 = 0x80;

fn bcd(v: u8) -> Option<u32> {
    let (hi, lo) = (v >> 4, v & 0x0f);
    (hi < 10 && lo < 10).then_some(hi as u32 * 10 + lo as u32)
}

fn to_bcd(v: u32) -> u8 {
    (((v / 10) << 4) | (v % 10)) as u8
}

/// Days from 1970-01-01 to `y-m-d` (Howard Hinnant's days_from_civil).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        2 if (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The time the 7 registers hold, as Unix seconds (UTC), if they hold a valid date from 2000
/// on (the chips count years 00..99; the DS3231's century bit adds 100). `None` for a halted
/// DS1307 or impossible values.
pub fn decode(r: &[u8; 7]) -> Option<u64> {
    if r[0] & DS1307_CH != 0 {
        return None;
    }
    let sec = bcd(r[0] & 0x7f)?;
    let min = bcd(r[1] & 0x7f)?;
    let hour = if r[2] & 0x40 != 0 {
        // 12-hour mode: bit 5 is PM.
        let h = bcd(r[2] & 0x1f)? % 12;
        h + if r[2] & 0x20 != 0 { 12 } else { 0 }
    } else {
        bcd(r[2] & 0x3f)?
    };
    let day = bcd(r[4] & 0x3f)?;
    let month = bcd(r[5] & 0x1f)?;
    let year = 2000 + bcd(r[6])? + if r[5] & 0x80 != 0 { 100 } else { 0 };
    if sec > 59 || min > 59 || hour > 23 || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year as i64, month, day);
    Some(days as u64 * 86_400 + hour as u64 * 3600 + min as u64 * 60 + sec as u64)
}

/// The 7 registers for Unix seconds `t` (24-hour mode, weekday 1 = Monday .. 7 = Sunday).
/// `None` before 2000 or from 2200 on (what the chips can hold).
pub fn encode(t: u64) -> Option<[u8; 7]> {
    let days = (t / 86_400) as i64;
    let rem = t % 86_400;
    // civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as u32;
    if !(2000..2200).contains(&year) {
        return None;
    }
    let weekday = ((days + 3).rem_euclid(7) + 1) as u32;
    let century = if year >= 2100 { 0x80 } else { 0 };
    Some([
        to_bcd((rem % 60) as u32),
        to_bcd((rem / 60 % 60) as u32),
        to_bcd((rem / 3600) as u32),
        to_bcd(weekday),
        to_bcd(day),
        to_bcd(month) | century,
        to_bcd(year % 100),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        // 2026-12-10 02:05:52 UTC, a leap day, the turn of 2100, a 12-hour register.
        for t in [1_796_868_352u64, 951_782_400 + 59 * 86_400 - 86_400, 4_102_444_799, 4_102_444_800, 946_684_800] {
            let r = encode(t).unwrap();
            assert_eq!(decode(&r), Some(t), "{t}: {r:02x?}");
        }
        assert_eq!(decode(&encode(1_796_868_352).unwrap()), Some(1_796_868_352));
        // 2026-12-10 02:05:52 is a Thursday (4).
        assert_eq!(encode(1_796_868_352).unwrap(), [0x52, 0x05, 0x02, 0x04, 0x10, 0x12, 0x26]);
    }

    #[test]
    fn twelve_hour_and_refusals() {
        // 11:30:00 PM in 12-hour mode, 2026-12-10.
        let r = [0x00, 0x30, 0x40 | 0x20 | 0x11, 4, 0x10, 0x12, 0x26];
        assert_eq!(decode(&r), Some(days_from_civil(2026, 12, 10) as u64 * 86_400 + 23 * 3600 + 30 * 60));
        // 12 AM is hour 0.
        let r = [0, 0, 0x40 | 0x12, 1, 1, 1, 0x26];
        assert_eq!(decode(&r), Some(days_from_civil(2026, 1, 1) as u64 * 86_400));
        // Halted, not BCD, impossible dates.
        assert_eq!(decode(&[0x80, 0, 0, 1, 1, 1, 0x26]), None);
        assert_eq!(decode(&[0x0a, 0, 0, 1, 1, 1, 0x26]), None);
        assert_eq!(decode(&[0, 0, 0, 1, 0x30, 0x02, 0x26]), None);
        assert_eq!(decode(&[0, 0, 0, 1, 0x29, 0x02, 0x25]), None);
        assert!(decode(&[0, 0, 0, 1, 0x29, 0x02, 0x24]).is_some());
        assert_eq!(encode(0), None);
    }
}
