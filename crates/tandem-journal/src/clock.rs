//! UTC dates and times without a calendar dependency: the journal's timestamps, file names
//! and the `--since` / `--until` flags.

use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: u64 = 86_400_000;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Days since 1970-01-01 to (year, month, day). Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-12-10`.
pub fn date(ms: u64) -> String {
    let (y, m, d) = civil_from_days((ms / DAY_MS) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `2026-12-10T14:30:00.123Z`: fixed width, so two stamps compare as text.
pub fn rfc3339(ms: u64) -> String {
    let (y, mo, d) = civil_from_days((ms / DAY_MS) as i64);
    let rest = ms % DAY_MS;
    let (h, mi, s, milli) = (
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000,
    );
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

/// `20261210-143000`, for the names of rolled text logs.
pub fn compact(ms: u64) -> String {
    let (y, mo, d) = civil_from_days((ms / DAY_MS) as i64);
    let rest = ms % DAY_MS;
    format!(
        "{y:04}{mo:02}{d:02}-{:02}{:02}{:02}",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60
    )
}

/// What a user may write for a point in time: `2026-12-10`, `2026-12-10T14:30`,
/// `2026-12-10T14:30:05Z`, `2026-12-10T14:30:05.250Z` (always UTC), or how long ago:
/// `90s`, `30m`, `2h`, `1d`.
pub fn parse_when(text: &str, now: u64) -> Result<u64, String> {
    let t = text.trim();
    if let Some(n) = t.strip_suffix(['s', 'm', 'h', 'd'])
        && let Ok(n) = n.parse::<u64>()
    {
        let unit = match t.as_bytes()[t.len() - 1] {
            b's' => 1000,
            b'm' => 60_000,
            b'h' => 3_600_000,
            _ => DAY_MS,
        };
        return Ok(now.saturating_sub(n.saturating_mul(unit)));
    }
    parse_absolute(t).ok_or_else(|| {
        format!("`{text}` is not a time: use 2026-12-10T14:30:00Z, 2026-12-10, or 30m / 2h / 1d")
    })
}

fn parse_absolute(t: &str) -> Option<u64> {
    let t = t.strip_suffix('Z').unwrap_or(t);
    let (date, time) = match t.split_once(['T', ' ']) {
        Some((d, h)) => (d, Some(h)),
        None => (t, None),
    };
    let mut it = date.split('-');
    let (y, m, d): (i64, u32, u32) = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut ms = u64::try_from(days_from_civil(y, m, d)).ok()? * DAY_MS;
    if let Some(time) = time {
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        let mut p = hms.split(':');
        let h: u64 = p.next()?.parse().ok()?;
        let mi: u64 = p.next()?.parse().ok()?;
        let s: u64 = p.next().map_or(Some(0), |s| s.parse().ok())?;
        if p.next().is_some() || h > 23 || mi > 59 || s > 59 {
            return None;
        }
        let milli: u64 = if frac.is_empty() {
            0
        } else {
            format!("{:0<3}", frac.get(..frac.len().min(3))?)
                .parse()
                .ok()?
        };
        ms += h * 3_600_000 + mi * 60_000 + s * 1000 + milli;
    }
    Some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        let ms = parse_absolute("2026-12-10T14:30:05.250Z").unwrap();
        assert_eq!(rfc3339(ms), "2026-12-10T14:30:05.250Z");
        assert_eq!(date(ms), "2026-12-10");
        assert_eq!(compact(ms), "20261210-143005");
        let leap = parse_absolute("2028-02-29").unwrap();
        assert_eq!(date(leap), "2028-02-29");
        assert_eq!(date(leap + DAY_MS), "2028-03-01");
    }

    #[test]
    fn parses_absolute_and_relative_times() {
        let now = parse_absolute("2026-12-10T12:00:00Z").unwrap();
        assert_eq!(parse_when("30m", now).unwrap(), now - 30 * 60_000);
        assert_eq!(parse_when("1d", now).unwrap(), now - DAY_MS);
        assert_eq!(
            parse_when("2026-12-10T11:00", now).unwrap(),
            now - 3_600_000
        );
        assert!(parse_when("yesterday", now).is_err());
        assert!(parse_when("2026-13-01", now).is_err());
        assert!(parse_when("2026-12-10T25:00", now).is_err());
    }

    #[test]
    fn text_order_is_time_order() {
        assert!(rfc3339(1_000_000_000_000) < rfc3339(1_000_000_000_001));
    }

    proptest::proptest! {
        #[test]
        fn civil_round_trips(days in 0i64..80_000) {
            let (y, m, d) = civil_from_days(days);
            proptest::prop_assert_eq!(days_from_civil(y, m, d), days);
        }

        #[test]
        fn formatted_stamps_parse_back(ms in 0u64..4_000_000_000_000) {
            proptest::prop_assert_eq!(parse_absolute(&rfc3339(ms)), Some(ms));
        }
    }
}
