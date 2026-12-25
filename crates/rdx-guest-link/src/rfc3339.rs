//! Times as the account service and billing send them, RFC 3339 with any offset, read to the
//! second. Billing's owner links and the account's signed-in devices are both listed with them.

/// Seconds since 1970 of an RFC 3339 time such as `2026-10-22T10:00:00.123456+00:00`.
pub fn unix_seconds(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let mut date_parts = date.split('-');
    let year = parse_digits(date_parts.next()?, 4)?;
    let month = parse_digits(date_parts.next()?, 2)?;
    let day = parse_digits(date_parts.next()?, 2)?;
    if date_parts.next().is_some() {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }

    let (clock, offset) = match rest.strip_suffix(['Z', 'z']) {
        Some(clock) => (clock, 0i64),
        None => {
            let at = rest.rfind(['+', '-'])?;
            let sign: i64 = if rest[at..].starts_with('-') { -1 } else { 1 };
            let (hours, minutes) = rest[at + 1..].split_once(':')?;
            let off_hours = parse_digits(hours, 2)?;
            let off_minutes = parse_digits(minutes, 2)?;
            if !(0..24).contains(&off_hours) || !(0..60).contains(&off_minutes) {
                return None;
            }
            let total_minutes = off_hours.checked_mul(60)?.checked_add(off_minutes)?;
            let offset = sign.checked_mul(total_minutes)?.checked_mul(60)?;
            (&rest[..at], offset)
        }
    };

    let clock = match clock.split_once('.') {
        Some((whole, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            whole
        }
        None => clock,
    };
    let mut clock_parts = clock.split(':');
    let hour = parse_digits(clock_parts.next()?, 2)?;
    let minute = parse_digits(clock_parts.next()?, 2)?;
    let second = parse_digits(clock_parts.next()?, 2)?;
    if clock_parts.next().is_some() {
        return None;
    }
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?
        .checked_add(hour.checked_mul(3600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?
        .checked_sub(offset)
}

fn parse_digits(text: &str, len: usize) -> Option<i64> {
    if text.len() != len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days from 1970-01-01 to the proleptic Gregorian date (Howard Hinnant's `days_from_civil`,
/// the inverse of `billing::civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let year = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = year.div_euclid(400);
    let year_of_era = year.checked_sub(era.checked_mul(400)?)?;
    let shifted_month = (month + 9) % 12;
    let of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let of_era = year_of_era
        .checked_mul(365)?
        .checked_add(year_of_era / 4)?
        .checked_sub(year_of_era / 100)?
        .checked_add(of_year)?;
    era.checked_mul(146_097)?
        .checked_add(of_era)?
        .checked_sub(719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_3339_times_read_to_the_second_in_any_offset() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            unix_seconds("2000-02-29T23:59:59.999999+00:00"),
            Some(951_868_799)
        );
        assert_eq!(
            unix_seconds("2026-10-22T12:00:00+02:00"),
            Some(1_792_663_200)
        );
        assert_eq!(
            unix_seconds("2026-10-22T10:00:00-00:00"),
            Some(1_792_663_200)
        );
        for text in [
            "",
            "2026-10-22",
            "2026-13-01T00:00:00Z",
            "2026-10-22T10:00:00",
            "soon",
            "2025-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-10-22T10:00:00+01:-30",
            "2026-10-22T10:00:00+01:+30",
            "2026-10-22T10:00:00+24:00",
            "2026-10-22T10:00:00+01:60",
            "2026-10-22T10:00:00.Z",
            "2026-10-22T10:00:00.12abcZ",
            "2026-10-22T10:00:00.1.2Z",
            "9999999999999999999-01-01T00:00:00Z",
        ] {
            assert_eq!(unix_seconds(text), None, "{text}");
        }
    }
}
