//! Time as the API and the log write it: UTC ISO 8601 with milliseconds, which
//! sorts as text.
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn now_iso() -> String {
    iso(now_ms())
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if month > 2 { month - 3 } else { month + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-11-25T08:21:20.123Z`.
pub fn iso(ms: i64) -> String {
    let (year, month, day) = civil(ms.div_euclid(86_400_000));
    let rest = ms.rem_euclid(86_400_000);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rest / 3_600_000, rest / 60_000 % 60, rest / 1_000 % 60, rest % 1_000)
}

/// Milliseconds of a time as `iso` writes one, `YYYY-MM-DDTHH:MM:SS[.fff]Z`:
/// the only form the daemon sends, stores or is sent back.
#[cfg(test)]
pub fn parse_iso(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let marks: &[(usize, u8)] = match bytes.len() {
        20 => &[(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (19, b'Z')],
        24 => &[(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (19, b'.'), (23, b'Z')],
        _ => return None,
    };
    if !marks.iter().all(|(at, mark)| bytes[*at] == *mark) {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<i64> {
        let part = text.get(from..to)?;
        part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse().ok())?
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let millis = if bytes.len() == 24 { number(20, 23)? } else { 0 };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32);
    if civil(days) != (year, month as u32, day as u32) {
        return None;
    }
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis)
}

/// Milliseconds of a time as other programs write one (RFC 3339): a date alone, or a date and a time with
/// seconds, a fraction and a zone or without them. A time with no zone is read as UTC.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let (text, bytes) = (text.trim(), text.trim().as_bytes());
    let number = |from: usize, to: usize| -> Option<i64> {
        let part = text.get(from..to)?;
        part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse().ok())?
    };
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32);
    if civil(days) != (year, month as u32, day as u32) {
        return None;
    }
    let mut ms = days * 86_400_000;
    if bytes.len() == 10 {
        return Some(ms);
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes.get(13) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (number(11, 13)?, number(14, 16)?);
    let mut at = 16;
    let mut second = 0;
    if bytes.get(16) == Some(&b':') {
        (second, at) = (number(17, 19)?, 19);
        if bytes.get(19) == Some(&b'.') {
            let digits = bytes[20..].iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            let mut millis = 0i64;
            for i in 0..3 {
                millis = millis * 10 + i64::from(if i < digits { bytes[20 + i] - b'0' } else { 0 });
            }
            ms += millis;
            at = 20 + digits;
        }
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    ms += hour * 3_600_000 + minute * 60_000 + second * 1_000;
    match text.get(at..)? {
        "" | "Z" | "z" => Some(ms),
        zone if zone.len() == 6 && zone.as_bytes()[3] == b':' => {
            let (tz_hour, tz_minute) = (number(at + 1, at + 3)?, number(at + 4, at + 6)?);
            if tz_hour > 23 || tz_minute > 59 {
                return None;
            }
            let offset = (tz_hour * 60 + tz_minute) * 60_000;
            match zone.as_bytes()[0] {
                b'+' => Some(ms - offset),
                b'-' => Some(ms + offset),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trips() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_795_594_880_123), "2026-11-25T08:21:20.123Z");
        for ms in [0, 1_795_594_880_123, 951_782_400_000, -86_400_001] {
            assert_eq!(parse_iso(&iso(ms)), Some(ms));
        }
    }

    #[test]
    fn parses_only_the_form_it_writes() {
        assert_eq!(parse_iso("2026-11-25T08:21:20Z"), Some(1_795_594_880_000));
        assert_eq!(parse_iso("2026-11-25T08:21:20.123Z"), Some(1_795_594_880_123));
        let others = [
            "2026-11-25",
            "2026-11-25T08:21",
            "2026-11-25T16:21:20.5+08:00",
            "2026-11-25t08:21:20z",
            "2026-11-25 08:21:20Z",
            " 2026-11-25T08:21:20Z",
        ];
        let invalid = [
            "",
            "soon",
            "2026-13-01T08:21:20Z",
            "2026-02-29T08:21:20Z",
            "2026-04-31T08:21:20Z",
            "2026-11-25T24:00:00Z",
            "2026-11-25T08:21:60Z",
            "2026-11-25T08:21:20.Z",
            "2026-11-25T08:21:2éZ",
        ];
        for bad in others.iter().chain(&invalid) {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
        assert!(parse_iso("2024-02-29T08:21:20Z").is_some());
    }

    #[test]
    fn a_time_another_program_wrote_is_read_with_its_zone_or_without() {
        let at = parse_iso("2026-11-25T08:21:20.123Z").unwrap();
        for same in ["2026-11-25T08:21:20.123Z", "2026-11-25T15:21:20.123+07:00", "2026-11-25T03:21:20.123456-05:00", " 2026-11-25 08:21:20.123 "] {
            assert_eq!(parse_rfc3339(same), Some(at), "{same}");
        }
        assert_eq!(parse_rfc3339("2026-11-25T08:21Z"), Some(at - 20_123));
        assert_eq!(parse_rfc3339("2026-11-25"), parse_iso("2026-11-25T00:00:00Z"));
        for wrong in [
            "",
            "tomorrow",
            "2026-13-01",
            "2026-02-30",
            "2026-11-25T08",
            "2026-11-25T08:21:20.Z",
            "2026-11-25T08:21:20+25:00",
            "2026-11-25T08:21:20+07:60",
            "2026-11-25T08:21:20+7",
            "2026-11-25T08:21:20 UTC",
            "Tue, 24 Nov 2026 15:38:40 +0700",
        ] {
            assert_eq!(parse_rfc3339(wrong), None, "{wrong}");
        }
    }
}
