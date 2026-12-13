//! When a job runs next.
//!
//! Three kinds of schedule, and each has one rule:
//!
//! - `at` runs once, at a fixed time, and never again.
//! - `every` runs on an interval, measured from the moment it is recomputed.
//! - `cron` runs on an expression, evaluated in the job's timezone.
//!
//! The timezone is the part worth care. A cron expression names a *wall-clock
//! time* — "09:00" means nine in the morning wherever the user is — so the
//! expression has to be evaluated against the local time, not against UTC. The
//! implementation shifts the local wall clock into UTC, evaluates there, and
//! shifts back; the offset is re-read at the candidate time so a daylight
//! saving change between now and the next run is accounted for.

use chrono::{DateTime, Datelike, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use crate::cron::{CronExpression, CronParseError};
use crate::types::{CronSchedule, ScheduleKind};

/// Why a schedule could not be used.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScheduleError {
    /// The cron expression is not valid.
    #[error("invalid cron expression '{expr}': {reason}")]
    InvalidExpression {
        /// The expression that was rejected.
        expr: String,
        /// Why it was rejected.
        reason: String,
    },
    /// The timezone is not one this machine knows.
    #[error("unknown timezone '{0}'")]
    UnknownTimezone(String),
    /// The schedule has no usable time in it.
    #[error("a {kind} schedule needs {needed}")]
    MissingField {
        /// Which kind of schedule this is.
        kind: &'static str,
        /// What the schedule needs.
        needed: &'static str,
    },
    /// A timezone was given for a schedule that does not use one.
    #[error("tz can only be used with cron schedules")]
    TimezoneWithoutCron,
}

/// Checks a schedule, and says what is wrong with it.
///
/// # Errors
///
/// Returns the reason the schedule could not be used.
pub fn validate(schedule: &CronSchedule) -> Result<(), ScheduleError> {
    if schedule.tz.is_some() && schedule.kind != ScheduleKind::Cron {
        return Err(ScheduleError::TimezoneWithoutCron);
    }
    match schedule.kind {
        ScheduleKind::At => {
            if schedule.at_ms.is_none_or(|at| at <= 0) {
                return Err(ScheduleError::MissingField {
                    kind: "at",
                    needed: "a timestamp",
                });
            }
        }
        ScheduleKind::Every => {
            if schedule.every_ms.is_none_or(|every| every <= 0) {
                return Err(ScheduleError::MissingField {
                    kind: "every",
                    needed: "an interval",
                });
            }
        }
        ScheduleKind::Cron => {
            let Some(expr) = schedule
                .expr
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            else {
                return Err(ScheduleError::MissingField {
                    kind: "cron",
                    needed: "a non-empty 'expr'",
                });
            };
            parse_expression(expr)?;
            if let Some(tz) = schedule.tz.as_deref() {
                parse_timezone(tz)?;
            }
        }
    }
    Ok(())
}

/// The next time a schedule fires, in milliseconds since the epoch.
///
/// Returns `None` when the schedule has no future: a one-shot in the past, or
/// an expression that cannot be evaluated.
pub fn next_run(schedule: &CronSchedule, now_ms: i64) -> Option<i64> {
    match schedule.kind {
        ScheduleKind::At => {
            let at = schedule.at_ms?;
            // A one-shot in the past never fires again. That is what makes it a
            // one-shot rather than a job that fires immediately and forever.
            (at > now_ms).then_some(at)
        }
        ScheduleKind::Every => {
            let every = schedule.every_ms?;
            if every <= 0 {
                return None;
            }
            Some(now_ms + every)
        }
        ScheduleKind::Cron => {
            let expr = schedule.expr.as_deref().map(str::trim)?;
            let expression = parse_expression(expr).ok()?;
            let zone = match schedule.tz.as_deref() {
                Some(tz) => parse_timezone(tz).ok()?,
                None => Tz::UTC,
            };
            next_cron_run(&expression, zone, now_ms)
        }
    }
}

/// Parses a cron expression.
///
/// # Errors
///
/// Returns the reason the expression was rejected.
pub fn parse_expression(expr: &str) -> Result<CronExpression, ScheduleError> {
    CronExpression::parse(expr).map_err(|err| match err {
        CronParseError::InvalidField {
            field,
            value,
            reason,
        } => ScheduleError::InvalidExpression {
            expr: value,
            reason: format!("{field}: {reason}"),
        },
        other => ScheduleError::InvalidExpression {
            expr: expr.to_string(),
            reason: other.to_string(),
        },
    })
}

/// Parses an IANA timezone.
///
/// # Errors
///
/// Returns [`ScheduleError::UnknownTimezone`] when the name is not one this
/// machine knows.
pub fn parse_timezone(tz: &str) -> Result<Tz, ScheduleError> {
    tz.parse::<Tz>()
        .map_err(|_| ScheduleError::UnknownTimezone(tz.to_string()))
}

/// The next time a cron expression fires in a zone.
fn next_cron_run(expression: &CronExpression, zone: Tz, now_ms: i64) -> Option<i64> {
    let now = DateTime::from_timestamp_millis(now_ms)?;
    let local_now = now.with_timezone(&zone);

    // The wall clock, as if it were UTC. Evaluating the expression here gives
    // the next matching *local* time.
    let wall_now = Utc
        .with_ymd_and_hms(
            local_now.year(),
            local_now.month(),
            local_now.day(),
            local_now.hour(),
            local_now.minute(),
            local_now.second(),
        )
        .single()?;

    let wall_next = expression.next_after(wall_now)?;
    // Shift the wall clock back into real time: the offset is read at the
    // candidate, so a daylight saving change between now and the next run is
    // accounted for.
    let real_next = wall_to_utc(wall_next.naive_utc(), zone);
    let candidate = real_next.timestamp_millis();

    // A candidate in the past means the offset shifted the wall clock across
    // the target; try once more from the candidate itself.
    if candidate <= now_ms {
        let wall_again = expression.next_after(wall_next)?;
        let real_again = wall_to_utc(wall_again.naive_utc(), zone);
        let second = real_again.timestamp_millis();
        return (second > now_ms).then_some(second);
    }
    Some(candidate)
}

/// Converts a wall-clock time in a zone to the UTC instant it names.
///
/// The offset is read at the candidate instant, and the result is checked by
/// converting it back: if the wall clock does not round-trip, the offset
/// changed across a daylight saving boundary and the second reading is used.
fn wall_to_utc(wall: chrono::NaiveDateTime, zone: Tz) -> DateTime<Utc> {
    let offset = zone.offset_from_utc_datetime(&wall);
    let candidate = wall - offset.fix();
    if candidate.and_utc().with_timezone(&zone).naive_local() == wall {
        return candidate.and_utc();
    }
    let offset = zone.offset_from_utc_datetime(&candidate.and_utc().naive_utc());
    (wall - offset.fix()).and_utc()
}

#[cfg(test)]
mod tests {
    use super::{ScheduleError, next_run, parse_expression, parse_timezone, validate};
    use crate::types::{CronSchedule, ScheduleKind};
    use chrono::{DateTime, Timelike};
    #[test]
    fn a_one_shot_runs_once_and_never_again() {
        let schedule = CronSchedule::at(2_000);
        assert_eq!(next_run(&schedule, 1_000), Some(2_000));
        // In the past: no future.
        assert_eq!(next_run(&schedule, 3_000), None);
    }

    #[test]
    fn an_interval_runs_now_plus_the_interval() {
        let schedule = CronSchedule::every(1_000);
        assert_eq!(next_run(&schedule, 500), Some(1_500));
    }

    #[test]
    fn an_interval_of_zero_never_runs() {
        assert_eq!(next_run(&CronSchedule::every(0), 500), None);
        assert_eq!(next_run(&CronSchedule::every(-1), 500), None);
    }

    #[test]
    fn a_cron_expression_finds_the_next_matching_time() {
        // Every minute: the next one is within a minute.
        let schedule = CronSchedule::cron("* * * * *", Some("UTC".into()));
        let now = 1_700_000_000_000;
        let next = next_run(&schedule, now).expect("a next run");
        assert!(next > now);
        assert!(next - now <= 60_000, "{next} is too far away");
    }

    #[test]
    fn a_cron_expression_is_evaluated_in_its_timezone() {
        // 09:00 in Tokyo is 00:00 UTC. A job at 09:00 Tokyo time must not
        // fire at 09:00 UTC.
        let tokyo = CronSchedule::cron("0 9 * * *", Some("Asia/Tokyo".into()));
        let utc = CronSchedule::cron("0 9 * * *", Some("UTC".into()));
        let now = 1_700_000_000_000;
        let tokyo_next = next_run(&tokyo, now).expect("a next run");
        let utc_next = next_run(&utc, now).expect("a next run");
        assert_ne!(tokyo_next, utc_next, "the timezone made no difference");
        // Nine in Tokyo is midnight UTC.
        let as_utc = DateTime::from_timestamp_millis(tokyo_next).expect("a time");
        let hour = as_utc
            .with_timezone(&parse_timezone("UTC").expect("UTC"))
            .hour();
        assert_eq!(hour, 0, "nine in Tokyo is not midnight UTC");
    }

    #[test]
    fn an_invalid_expression_is_reported() {
        let schedule = CronSchedule::cron("not a cron expression", None);
        let error = validate(&schedule).unwrap_err();
        assert!(matches!(error, ScheduleError::InvalidExpression { .. }));
    }

    #[test]
    fn an_unknown_timezone_is_reported() {
        let schedule = CronSchedule::cron("0 9 * * *", Some("Mars/Olympus".into()));
        let error = validate(&schedule).unwrap_err();
        assert_eq!(error, ScheduleError::UnknownTimezone("Mars/Olympus".into()));
    }

    #[test]
    fn a_timezone_on_a_non_cron_schedule_is_refused() {
        let schedule = CronSchedule {
            kind: ScheduleKind::Every,
            every_ms: Some(1_000),
            tz: Some("UTC".into()),
            ..Default::default()
        };
        assert_eq!(
            validate(&schedule).unwrap_err(),
            ScheduleError::TimezoneWithoutCron
        );
    }

    #[test]
    fn a_schedule_with_nothing_in_it_is_refused() {
        assert!(matches!(
            validate(&CronSchedule::default()).unwrap_err(),
            ScheduleError::MissingField { .. }
        ));
        assert!(matches!(
            validate(&CronSchedule::cron("", None)).unwrap_err(),
            ScheduleError::MissingField { .. }
        ));
    }

    #[test]
    fn an_expression_is_parsed_once_and_reused() {
        let expression = parse_expression("0 9 * * *").expect("parse");
        let at = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .expect("a date")
            .and_hms_opt(9, 0, 0)
            .expect("a time")
            .and_utc();
        assert!(expression.matches(at));
    }
}
