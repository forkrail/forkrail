//! The dates AWS's protocols write, from Unix time. No clock but the server's, and only UTC.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Year, month, day of a count of days since 1970.
fn date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month as u32, (doy - (153 * mp + 2) / 5 + 1) as u32)
}

/// Days since 1970 of a date.
fn days(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = i64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// `2026-12-27T08:00:00.000Z`
pub fn iso(ms: i64) -> String {
    let (secs, left) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (y, m, d) = date(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{left:03}Z", t / 3600, t / 60 % 60, t % 60)
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `Sun, 27 Dec 2026 08:00:00 GMT`, as HTTP's dates are.
pub fn http(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let day = secs.div_euclid(86_400);
    let (y, m, d) = date(day);
    let t = secs.rem_euclid(86_400);
    format!("{}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT", DAYS[day.rem_euclid(7) as usize], MONTHS[m as usize - 1], t / 3600, t / 60 % 60, t % 60)
}

/// Unix seconds of an HTTP date.
pub fn from_http(text: &str) -> Option<i64> {
    let mut parts = text.split_once(", ")?.1.split(' ');
    let day = parts.next()?.parse().ok()?;
    let month = parts.next()?;
    let month = MONTHS.iter().position(|m| *m == month)? as u32 + 1;
    let year = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':').map(str::parse::<i64>);
    let (h, m, s) = (clock.next()?.ok()?, clock.next()?.ok()?, clock.next()?.ok()?);
    Some(days(year, month, day) * 86_400 + h * 3600 + m * 60 + s)
}

/// Unix seconds of a signature's `20261227T080000Z`.
pub fn from_basic(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| text.get(r)?.parse::<u32>().ok();
    let (y, mo, d) = (n(0..4)?, n(4..6)?, n(6..8)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days(i64::from(y), mo, d) * 86_400 + i64::from(n(9..11)? * 3600 + n(11..13)? * 60 + n(13..15)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_go_there_and_back() {
        for secs in [0, 951_782_400, 1_709_164_800, 1_798_360_771, 4_102_444_799] {
            assert_eq!(from_http(&http(secs * 1000)), Some(secs), "{secs}");
            let basic: String = iso(secs * 1000).replace(['-', ':'], "").replace(".000", "");
            assert_eq!(from_basic(&basic), Some(secs), "{basic}");
        }
        assert_eq!(http(1_798_360_771_000), "Sun, 27 Dec 2026 08:39:31 GMT");
        assert_eq!(iso(1_798_360_771_042), "2026-12-27T08:39:31.042Z");
        assert_eq!(from_basic("20261327T080000Z"), None);
    }
}
