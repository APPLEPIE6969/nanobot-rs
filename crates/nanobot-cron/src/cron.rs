//! Cron expressions.
//!
//! Five fields: minute, hour, day of month, month, day of week. Each is a
//! list of allowed values, with `*`, `*/step`, `a-b`, `a-b/step` and
//! comma-separated lists.
//!
//! This is implemented here rather than taken from a crate for two reasons.
//! The obvious crate changed its API and its time library between versions, so
//! depending on it means depending on a specific major version's shape; and a
//! public release should not pull a second time library in beside the one it
//! already uses.
//!
//! The day-of-month and day-of-week fields follow Vixie cron's rule: when
//! *both* are restricted, a day matches if *either* does. That is what
//! `croniter` — which upstream uses — does, and what a user writing
//! `0 9 1 * 1` expects.

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};

/// A cron expression that could not be parsed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CronParseError {
    /// The expression does not have five fields.
    #[error("a cron expression needs five fields, got {0}")]
    WrongFieldCount(usize),
    /// One field could not be parsed.
    #[error("invalid {field} field '{value}': {reason}")]
    InvalidField {
        /// Which field it was.
        field: &'static str,
        /// What was written.
        value: String,
        /// Why it was rejected.
        reason: String,
    },
}

/// A parsed cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpression {
    minute: u64,
    hour: u64,
    day_of_month: u64,
    month: u64,
    day_of_week: u64,
    /// Whether each field was restricted, for the day-of-month/day-of-week rule.
    dom_restricted: bool,
    dow_restricted: bool,
}

/// The month names a cron expression accepts.
const MONTH_NAMES: &[(&str, u32)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

/// The day names a cron expression accepts.
const DAY_NAMES: &[(&str, u32)] = &[
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

impl CronExpression {
    /// Parses an expression.
    ///
    /// # Errors
    ///
    /// Returns the reason the expression was rejected.
    pub fn parse(expression: &str) -> Result<Self, CronParseError> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CronParseError::WrongFieldCount(fields.len()));
        }
        let minute = parse_field("minute", fields[0], 0, 59, &[])?;
        let hour = parse_field("hour", fields[1], 0, 23, &[])?;
        let day_of_month = parse_field("day of month", fields[2], 1, 31, &[])?;
        let month = parse_field("month", fields[3], 1, 12, MONTH_NAMES)?;
        // 7 is Sunday as well as 0, which is a common spelling.
        let mut day_of_week = parse_field("day of week", fields[4], 0, 7, DAY_NAMES)?;
        if day_of_week & (1u64 << 7) != 0 {
            day_of_week |= 1;
            day_of_week &= !(1u64 << 7);
        }
        Ok(Self {
            minute,
            hour,
            day_of_month,
            month,
            day_of_week,
            dom_restricted: !is_wildcard(fields[2]),
            dow_restricted: !is_wildcard(fields[4]),
        })
    }

    /// Whether a moment matches the expression.
    pub fn matches(&self, at: DateTime<Utc>) -> bool {
        let minute = 1u64 << at.minute();
        let hour = 1u64 << at.hour();
        let month = 1u64 << at.month();
        let dom = 1u64 << at.day();
        let dow = 1u64 << at.weekday().num_days_from_sunday();

        if self.minute & minute == 0 || self.hour & hour == 0 || self.month & month == 0 {
            return false;
        }
        // The Vixie rule: with both fields restricted, either matching is
        // enough.
        match (self.dom_restricted, self.dow_restricted) {
            (true, true) => self.day_of_month & dom != 0 || self.day_of_week & dow != 0,
            (true, false) => self.day_of_month & dom != 0,
            (false, true) => self.day_of_week & dow != 0,
            (false, false) => true,
        }
    }

    /// The next moment after `from` that matches, in UTC.
    ///
    /// Searches minute by minute, but skips whole months, days and hours when
    /// they cannot match — so the cost is bounded by the answer rather than by
    /// the distance to it.
    pub fn next_after(&self, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Start at the next whole minute: a schedule fires on the minute, and
        // a job that has just run should not run again in the same minute.
        let mut candidate = from
            .with_second(0)?
            .with_nanosecond(0)?
            .checked_add_signed(chrono::Duration::minutes(1))?;

        // Five years is Vixie cron's own limit, and it is enough to say "this
        // expression never fires" — 29 February is the awkward one.
        let limit = from.checked_add_signed(chrono::Duration::days(366 * 5))?;

        while candidate <= limit {
            let month = 1u64 << candidate.month();
            if self.month & month == 0 {
                candidate = start_of_next_month(candidate)?;
                continue;
            }
            if !self.day_matches(candidate) {
                candidate = start_of_next_day(candidate)?;
                continue;
            }
            let hour = 1u64 << candidate.hour();
            if self.hour & hour == 0 {
                candidate = start_of_next_hour(candidate)?;
                continue;
            }
            let minute = 1u64 << candidate.minute();
            if self.minute & minute == 0 {
                candidate = candidate.checked_add_signed(chrono::Duration::minutes(1))?;
                continue;
            }
            return Some(candidate);
        }
        None
    }

    /// Whether the day of the month and day of week match.
    fn day_matches(&self, at: DateTime<Utc>) -> bool {
        let dom = 1u64 << at.day();
        let dow = 1u64 << at.weekday().num_days_from_sunday();
        match (self.dom_restricted, self.dow_restricted) {
            (true, true) => self.day_of_month & dom != 0 || self.day_of_week & dow != 0,
            (true, false) => self.day_of_month & dom != 0,
            (false, true) => self.day_of_week & dow != 0,
            (false, false) => true,
        }
    }
}

/// Whether a field is the wildcard.
fn is_wildcard(field: &str) -> bool {
    field.trim() == "*"
}

/// Parses one field into a bitmask.
fn parse_field(
    name: &'static str,
    spec: &str,
    min: u32,
    max: u32,
    names: &[(&str, u32)],
) -> Result<u64, CronParseError> {
    let mut mask = 0u64;
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(CronParseError::InvalidField {
                field: name,
                value: spec.to_string(),
                reason: "an empty value".to_string(),
            });
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step = step
                    .parse::<u32>()
                    .map_err(|_| CronParseError::InvalidField {
                        field: name,
                        value: spec.to_string(),
                        reason: format!("'{step}' is not a step"),
                    })?;
                if step == 0 {
                    return Err(CronParseError::InvalidField {
                        field: name,
                        value: spec.to_string(),
                        reason: "a step of zero never matches".to_string(),
                    });
                }
                (range, step)
            }
            None => (part, 1),
        };

        let (start, end) = if range == "*" {
            (min as u64, max as u64)
        } else {
            match range.split_once('-') {
                Some((start, end)) => {
                    let start = parse_value(name, spec, start, min, max, names)?;
                    let end = parse_value(name, spec, end, min, max, names)?;
                    if start > end {
                        return Err(CronParseError::InvalidField {
                            field: name,
                            value: spec.to_string(),
                            reason: format!("{start} is after {end}"),
                        });
                    }
                    (start, end)
                }
                None => {
                    let value = parse_value(name, spec, range, min, max, names)?;
                    (value, value)
                }
            }
        };

        let mut value = start;
        while value <= end {
            mask |= 1u64 << value;
            value += step as u64;
        }
    }
    Ok(mask)
}

/// Parses one number or name.
fn parse_value(
    field: &'static str,
    spec: &str,
    value: &str,
    min: u32,
    max: u32,
    names: &[(&str, u32)],
) -> Result<u64, CronParseError> {
    let value = value.trim();
    let number = if let Ok(number) = value.parse::<u32>() {
        number as u64
    } else {
        let lowered = value.to_ascii_lowercase();
        match names
            .iter()
            .find(|(name, _)| *name == lowered)
            .map(|(_, number)| *number)
        {
            Some(number) => number as u64,
            None => {
                return Err(CronParseError::InvalidField {
                    field,
                    value: spec.to_string(),
                    reason: format!("'{value}' is not a number"),
                });
            }
        }
    };
    if number < min as u64 || number > max as u64 {
        return Err(CronParseError::InvalidField {
            field,
            value: spec.to_string(),
            reason: format!("{number} is outside {min}-{max}"),
        });
    }
    Ok(number)
}

/// The first minute of the next month.
fn start_of_next_month(at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (year, month) = if at.month() == 12 {
        (at.year() + 1, 1)
    } else {
        (at.year(), at.month() + 1)
    };
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).single()
}

/// The first minute of the next day.
fn start_of_next_day(at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let next = at.date_naive().succ_opt()?;
    Utc.from_local_datetime(&next.and_hms_opt(0, 0, 0)?)
        .single()
}

/// The first minute of the next hour.
///
/// The hour after 23:xx is 00:xx the next day, which is why this does not
/// simply add an hour: `and_hms_opt(24, ...)` does not exist.
fn start_of_next_hour(at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let naive = at.date_naive();
    let next = if at.hour() == 23 {
        naive.succ_opt()?.and_hms_opt(0, 0, 0)?
    } else {
        naive.and_hms_opt(at.hour() + 1, 0, 0)?
    };
    Utc.from_local_datetime(&next).single()
}

#[cfg(test)]
mod tests {
    use super::{CronExpression, CronParseError};
    use chrono::{DateTime, NaiveDateTime, Utc};

    fn at(text: &str) -> DateTime<Utc> {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
            .expect("a time")
            .and_utc()
    }

    #[test]
    fn an_expression_needs_five_fields() {
        let error = CronExpression::parse("0 9 * *").unwrap_err();
        assert_eq!(error, CronParseError::WrongFieldCount(4));
    }

    #[test]
    fn every_minute_matches_everything() {
        let expression = CronExpression::parse("* * * * *").expect("parse");
        assert!(expression.matches(at("2026-12-13 10:00:00")));
    }

    #[test]
    fn a_specific_time_matches_only_that_time() {
        let expression = CronExpression::parse("30 9 * * *").expect("parse");
        assert!(expression.matches(at("2026-12-13 09:30:00")));
        assert!(!expression.matches(at("2026-12-13 09:31:00")));
        assert!(!expression.matches(at("2026-12-13 10:30:00")));
    }

    #[test]
    fn a_step_is_honoured() {
        let expression = CronExpression::parse("*/15 * * * *").expect("parse");
        assert!(expression.matches(at("2026-12-13 10:00:00")));
        assert!(expression.matches(at("2026-12-13 10:15:00")));
        assert!(expression.matches(at("2026-12-13 10:45:00")));
        assert!(!expression.matches(at("2026-12-13 10:16:00")));
    }

    #[test]
    fn a_list_is_honoured() {
        let expression = CronExpression::parse("0,15,45 * * * *").expect("parse");
        assert!(expression.matches(at("2026-12-13 10:00:00")));
        assert!(expression.matches(at("2026-12-13 10:15:00")));
        assert!(expression.matches(at("2026-12-13 10:45:00")));
        assert!(!expression.matches(at("2026-12-13 10:30:00")));
    }

    #[test]
    fn a_range_is_honoured() {
        let expression = CronExpression::parse("0 9-17 * * *").expect("parse");
        assert!(expression.matches(at("2026-12-13 09:00:00")));
        assert!(expression.matches(at("2026-12-13 17:00:00")));
        assert!(!expression.matches(at("2026-12-13 18:00:00")));
        assert!(!expression.matches(at("2026-12-13 08:00:00")));
    }

    #[test]
    fn names_are_honoured() {
        let expression = CronExpression::parse("0 9 * jan mon").expect("parse");
        // 13 December 2026 is a Sunday, and not January.
        assert!(!expression.matches(at("2026-12-13 09:00:00")));
        // 12 January 2026 is a Monday.
        assert!(expression.matches(at("2026-01-12 09:00:00")));
    }

    #[test]
    fn seven_is_sunday_too() {
        let expression = CronExpression::parse("0 9 * * 7").expect("parse");
        assert!(expression.matches(at("2026-12-13 09:00:00")));
    }

    #[test]
    fn the_next_run_is_the_next_matching_minute() {
        let expression = CronExpression::parse("0 9 * * *").expect("parse");
        let next = expression
            .next_after(at("2026-12-13 09:00:00"))
            .expect("a next run");
        assert_eq!(next, at("2026-12-14 09:00:00"));
    }

    #[test]
    fn the_next_run_skips_to_the_next_day_when_the_hour_has_passed() {
        let expression = CronExpression::parse("0 9 * * *").expect("parse");
        let next = expression
            .next_after(at("2026-12-13 10:00:00"))
            .expect("a next run");
        assert_eq!(next, at("2026-12-14 09:00:00"));
    }

    #[test]
    fn the_next_run_skips_to_the_next_month_when_the_day_does_not_match() {
        let expression = CronExpression::parse("0 9 1 * *").expect("parse");
        let next = expression
            .next_after(at("2026-12-13 10:00:00"))
            .expect("a next run");
        assert_eq!(next, at("2027-01-01 09:00:00"));
    }

    #[test]
    fn an_expression_that_never_fires_has_no_next_run() {
        // 30 February.
        let expression = CronExpression::parse("0 9 30 2 *").expect("parse");
        assert!(expression.next_after(at("2026-01-01 00:00:00")).is_none());
    }

    #[test]
    fn a_restricted_day_of_month_and_day_of_week_match_either() {
        // The Vixie rule, and what croniter does.
        let expression = CronExpression::parse("0 9 13 * 0").expect("parse");
        // 13 December 2026 is a Sunday: the day of the month matches.
        assert!(expression.matches(at("2026-12-13 09:00:00")));
        // 14 December 2026 is a Monday: neither matches.
        assert!(!expression.matches(at("2026-12-14 09:00:00")));
        // 20 December 2026 is a Sunday: the day of the week matches.
        assert!(expression.matches(at("2026-12-20 09:00:00")));
    }

    #[test]
    fn an_unrestricted_day_of_month_uses_the_day_of_week_alone() {
        let expression = CronExpression::parse("0 9 * * 0").expect("parse");
        assert!(expression.matches(at("2026-12-13 09:00:00")));
        assert!(!expression.matches(at("2026-12-14 09:00:00")));
    }

    #[test]
    fn an_out_of_range_value_is_rejected() {
        let error = CronExpression::parse("0 25 * * *").unwrap_err();
        assert!(matches!(error, CronParseError::InvalidField { .. }));
    }

    #[test]
    fn a_step_of_zero_is_rejected() {
        let error = CronExpression::parse("*/0 * * * *").unwrap_err();
        assert!(matches!(error, CronParseError::InvalidField { .. }));
    }

    #[test]
    fn a_name_that_is_not_a_name_is_rejected() {
        let error = CronExpression::parse("0 9 * xyz *").unwrap_err();
        assert!(matches!(error, CronParseError::InvalidField { .. }));
    }
}
