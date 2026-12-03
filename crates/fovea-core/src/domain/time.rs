//! Time and schedule semantics for Fovea.
//!
//! Fovea strictly separates two categories of timestamps:
//! 1. **UTC audit timestamps** ([`UtcTimestamp`]): canonical ISO 8601 UTC strings with
//!    millisecond precision (`YYYY-MM-DDTHH:MM:SS.sssZ`), used for `created_at`,
//!    `modified_at`, `completed_at`, `dropped_at`, `deleted_at`, and `last_reviewed_at`.
//! 2. **Floating local schedule times** ([`FloatingLocalDateTime`]): timezone-less local
//!    wall-clock timestamps (`YYYY-MM-DDTHH:MM`), used for `defer_at` and `due_at`.
//!    Date-only inputs (`YYYY-MM-DD`) normalize to `00:00` for defer dates and `23:59`
//!    for due dates.

use std::fmt;
use std::str::FromStr;

use chrono::{
    DateTime, Datelike, Months, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeDelta,
    Timelike, Utc,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::error::{CoreError, CoreResult};

const MIN_SUPPORTED_YEAR: i32 = 0;
const MAX_SUPPORTED_YEAR: i32 = 9999;

fn validate_year(year: i32) -> CoreResult<()> {
    if (MIN_SUPPORTED_YEAR..=MAX_SUPPORTED_YEAR).contains(&year) {
        Ok(())
    } else {
        Err(CoreError::Validation(format!(
            "year {year} is out of supported range {MIN_SUPPORTED_YEAR:04}..={MAX_SUPPORTED_YEAR:04}"
        )))
    }
}

/// Canonical UTC audit timestamp stored as ISO 8601 with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`, e.g. `2026-12-03T06:30:00.000Z`).
///
/// Fixed-width UTC formatting ensures chronological order equals lexicographical order
/// in SQLite queries and merge comparisons.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtcTimestamp(String);

impl UtcTimestamp {
    /// Captures the current system wall-clock time in UTC (millisecond precision).
    pub fn now() -> Self {
        let now = Utc::now();
        match Self::from_datetime(now) {
            Ok(ts) => ts,
            Err(_) if now.year() < MIN_SUPPORTED_YEAR => {
                Self("0000-01-01T00:00:00.000Z".to_string())
            }
            Err(_) => Self("9999-12-31T23:59:59.999Z".to_string()),
        }
    }

    /// Creates a [`UtcTimestamp`] from a `chrono::DateTime<Utc>`, ensuring the year
    /// fits within the fixed 4-digit RFC 3339 range `0000..=9999`.
    pub fn from_datetime(dt: DateTime<Utc>) -> CoreResult<Self> {
        validate_year(dt.year())?;
        Ok(Self(dt.to_rfc3339_opts(SecondsFormat::Millis, true)))
    }

    /// Creates a [`UtcTimestamp`] from Unix epoch milliseconds, ensuring the resulting
    /// UTC year falls within `0000..=9999`.
    pub fn from_millis(epoch_ms: i64) -> CoreResult<Self> {
        let dt = DateTime::<Utc>::from_timestamp_millis(epoch_ms).ok_or_else(|| {
            CoreError::Validation(format!("invalid UTC epoch milliseconds: {epoch_ms}"))
        })?;
        Self::from_datetime(dt)
    }

    /// Parses an RFC 3339 / ISO 8601 timestamp with an explicit timezone offset and
    /// normalizes it to canonical UTC millisecond format (`YYYY-MM-DDTHH:MM:SS.sssZ`).
    pub fn parse(input: &str) -> CoreResult<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "UTC timestamp must not be empty".to_string(),
            ));
        }
        let parsed = DateTime::parse_from_rfc3339(trimmed).map_err(|err| {
            CoreError::Validation(format!("invalid RFC 3339 UTC timestamp '{trimmed}': {err}"))
        })?;
        Self::from_datetime(parsed.with_timezone(&Utc))
    }

    /// Returns the canonical ISO 8601 UTC string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Converts this timestamp into `chrono::DateTime<Utc>`.
    pub fn to_datetime(&self) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&self.0)
            .expect("UtcTimestamp always stores a valid 4-digit-year RFC 3339 string")
            .with_timezone(&Utc)
    }

    /// Returns Unix epoch milliseconds.
    pub fn to_millis(&self) -> i64 {
        self.to_datetime().timestamp_millis()
    }

    /// Returns a timestamp guaranteed to be strictly later than `self` (by at least 1 ms),
    /// ensuring `modified_at` monotonically advances even under sub-millisecond updates.
    ///
    /// If `self` is already at the maximum supported timestamp (`9999-12-31T23:59:59.999Z`),
    /// returns `self.clone()` instead of panicking.
    pub fn advance_monotonically(&self) -> Self {
        let now = Self::now();
        if now.to_millis() > self.to_millis() {
            now
        } else {
            match self
                .to_millis()
                .checked_add(1)
                .and_then(|ms| Self::from_millis(ms).ok())
            {
                Some(next) => next,
                None => self.clone(),
            }
        }
    }
}

impl fmt::Display for UtcTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for UtcTimestamp {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for UtcTimestamp {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for UtcTimestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for UtcTimestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

/// Schedule field role used to choose default wall-clock times for date-only inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    /// Defer date (`defer_at`): date-only input defaults to `00:00`.
    Defer,
    /// Due date (`due_at`): date-only input defaults to `23:59`.
    Due,
}

impl ScheduleKind {
    /// Returns the default `(hour, minute)` wall-clock time for date-only schedules.
    pub const fn default_time(self) -> (u32, u32) {
        match self {
            Self::Defer => (0, 0),
            Self::Due => (23, 59),
        }
    }
}

/// Quick schedule adjustment options matching the inspector's segmented offset buttons
/// (`今天 | +1 天 | +1 周 | +1 个月`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleQuickOffset {
    /// Set schedule date to `today`.
    Today,
    /// Advance (or shift) schedule date by `n` calendar days.
    PlusDays(i64),
    /// Advance (or shift) schedule date by `n` weeks (`n * 7` days).
    PlusWeeks(i64),
    /// Advance schedule date by `n` calendar months (clamping month-end days, e.g. Jan 31 -> Feb 28/29).
    PlusMonths(u32),
}

/// Floating local date-time without any timezone offset (`YYYY-MM-DDTHH:MM`).
///
/// Interpreted in the device's current local timezone wherever the user opens Fovea.
/// Fixed-width `YYYY-MM-DDTHH:MM` formatting ensures chronological order matches
/// lexicographical order in SQLite queries and effective-attribute comparisons.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FloatingLocalDateTime(String);

/// Alias emphasizing schedule-specification semantics for floating local date-times.
pub type LocalDateTimeSpec = FloatingLocalDateTime;

impl FloatingLocalDateTime {
    /// Constructs a canonical floating local date-time from date and hour/minute components,
    /// validating that the year falls within the fixed 4-digit range `0000..=9999`.
    pub fn from_date_and_time(date: NaiveDate, hour: u32, minute: u32) -> CoreResult<Self> {
        validate_year(date.year())?;
        let time = NaiveTime::from_hms_opt(hour, minute, 0).ok_or_else(|| {
            CoreError::Validation(format!(
                "invalid local time component: {hour:02}:{minute:02}"
            ))
        })?;
        let dt = NaiveDateTime::new(date, time);
        Ok(Self(dt.format("%Y-%m-%dT%H:%M").to_string()))
    }

    /// Parses a floating local date-time string.
    ///
    /// Supported formats:
    /// - `YYYY-MM-DD` (requires `default_kind`: `Defer` -> `00:00`, `Due` -> `23:59`)
    /// - `YYYY-MM-DDTHH:MM` or `YYYY-MM-DD HH:MM`
    /// - `YYYY-MM-DDTHH:MM:SS` or `YYYY-MM-DD HH:MM:SS` (validated and normalized to minute precision `YYYY-MM-DDTHH:MM`)
    ///
    /// Any timezone designator (`Z`, `+HH:MM`, `-HH:MM` after the time portion) is rejected.
    pub fn parse(input: &str, default_kind: Option<ScheduleKind>) -> CoreResult<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "floating local date-time must not be empty".to_string(),
            ));
        }

        // Date-only input: exact YYYY-MM-DD
        if trimmed.len() == 10 {
            let date = parse_strict_date(trimmed)?;
            let (hour, minute) = match default_kind {
                Some(ScheduleKind::Defer) => (0, 0),
                Some(ScheduleKind::Due) => (23, 59),
                None => {
                    return Err(CoreError::Validation(format!(
                        "date-only value '{trimmed}' requires ScheduleKind (Defer or Due) to fill default time"
                    )));
                }
            };
            return Self::from_date_and_time(date, hour, minute);
        }

        // Date + time input: YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM:SS (space separator also normalized)
        let bytes = trimmed.as_bytes();
        if bytes.len() < 16 || (bytes[10] != b'T' && bytes[10] != b' ') {
            return Err(CoreError::Validation(format!(
                "invalid floating local date-time '{trimmed}': expected YYYY-MM-DD or YYYY-MM-DDTHH:MM"
            )));
        }

        let date_str = &trimmed[..10];
        let time_str = &trimmed[11..];

        if time_str.contains('Z')
            || time_str.contains('z')
            || time_str.contains('+')
            || time_str.contains('-')
        {
            return Err(CoreError::Validation(format!(
                "floating local date-time '{trimmed}' must not include a timezone offset"
            )));
        }

        let date = parse_strict_date(date_str)?;
        let (hour, minute) = parse_strict_time(time_str, trimmed)?;
        Self::from_date_and_time(date, hour, minute)
    }

    /// Parses a strict date+time string (`YYYY-MM-DDTHH:MM`, or with seconds) without
    /// applying any date-only default.
    pub fn parse_datetime(input: &str) -> CoreResult<Self> {
        Self::parse(input, None)
    }

    /// Returns the canonical `YYYY-MM-DDTHH:MM` string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the `YYYY-MM-DD` date slice.
    pub fn date_part(&self) -> &str {
        &self.0[..10]
    }

    /// Returns the `HH:MM` time slice.
    pub fn time_part(&self) -> &str {
        &self.0[11..16]
    }

    /// Converts to a `chrono::NaiveDateTime` (seconds set to `0`).
    pub fn to_naive(&self) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(&self.0, "%Y-%m-%dT%H:%M")
            .expect("FloatingLocalDateTime always stores a valid YYYY-MM-DDTHH:MM string")
    }

    /// Returns the calendar date portion as a `chrono::NaiveDate`.
    pub fn date(&self) -> NaiveDate {
        self.to_naive().date()
    }

    /// Returns the wall-clock time portion as a `chrono::NaiveTime`.
    pub fn time(&self) -> NaiveTime {
        self.to_naive().time()
    }
}

/// Applies an inspector quick schedule adjustment (`今天`, `+1 天`, `+1 周`, `+1 个月`).
///
/// Semantics:
/// - **Time of day**: if `current` is present, its existing `HH:MM` wall-clock time is preserved
///   (so custom times such as `09:30` are not overwritten by clicking `+1 天` or `今天`);
///   if `current` is `None`, the default time for `kind` is used (`00:00` for `Defer`, `23:59` for `Due`).
/// - **Base date**:
///   - [`ScheduleQuickOffset::Today`] always targets `today`.
///   - Relative offsets (`PlusDays`, `PlusWeeks`, `PlusMonths`) start from `current.date()`
///     when `current` exists and is strictly after `today`, otherwise from `today`.
/// - **Month clamping & bounds**: `PlusMonths` clamps month-end overflow to the last valid day
///   of the target month (e.g., Jan 31 + 1 month -> Feb 28 in common years, Feb 29 in leap years).
///   The resulting year is validated to lie within `0000..=9999`.
pub fn apply_quick_offset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    offset: ScheduleQuickOffset,
    kind: ScheduleKind,
) -> CoreResult<FloatingLocalDateTime> {
    let (hour, minute) = match current {
        Some(dt) => {
            let t = dt.time();
            (t.hour(), t.minute())
        }
        None => kind.default_time(),
    };

    let base_date = match current {
        Some(dt) if dt.date() > today => dt.date(),
        _ => today,
    };

    let target_date = match offset {
        ScheduleQuickOffset::Today => today,
        ScheduleQuickOffset::PlusDays(days) => {
            let delta = TimeDelta::try_days(days).ok_or_else(|| {
                CoreError::Validation(format!("quick offset days out of range: {days}"))
            })?;
            base_date.checked_add_signed(delta).ok_or_else(|| {
                CoreError::Validation(format!(
                    "date overflow applying +{days} days to {base_date}"
                ))
            })?
        }
        ScheduleQuickOffset::PlusWeeks(weeks) => {
            let delta = TimeDelta::try_weeks(weeks).ok_or_else(|| {
                CoreError::Validation(format!("quick offset weeks out of range: {weeks}"))
            })?;
            base_date.checked_add_signed(delta).ok_or_else(|| {
                CoreError::Validation(format!(
                    "date overflow applying +{weeks} weeks to {base_date}"
                ))
            })?
        }
        ScheduleQuickOffset::PlusMonths(months) => base_date
            .checked_add_months(Months::new(months))
            .ok_or_else(|| {
                CoreError::Validation(format!(
                    "date overflow applying +{months} months to {base_date}"
                ))
            })?,
    };

    FloatingLocalDateTime::from_date_and_time(target_date, hour, minute)
}

/// Normalizes a user-supplied defer schedule string to canonical `YYYY-MM-DDTHH:MM`.
///
/// A date-only input (`YYYY-MM-DD`) defaults to `00:00` local time.
pub fn normalize_defer_at(input: &str) -> CoreResult<FloatingLocalDateTime> {
    FloatingLocalDateTime::parse(input, Some(ScheduleKind::Defer))
}

/// Normalizes a user-supplied due schedule string to canonical `YYYY-MM-DDTHH:MM`.
///
/// A date-only input (`YYYY-MM-DD`) defaults to `23:59` local time.
pub fn normalize_due_at(input: &str) -> CoreResult<FloatingLocalDateTime> {
    FloatingLocalDateTime::parse(input, Some(ScheduleKind::Due))
}

/// Normalizes a user-supplied schedule string according to its [`ScheduleKind`].
pub fn normalize_schedule_time(
    input: &str,
    kind: ScheduleKind,
) -> CoreResult<FloatingLocalDateTime> {
    FloatingLocalDateTime::parse(input, Some(kind))
}

fn parse_strict_date(s: &str) -> CoreResult<NaiveDate> {
    let b = s.as_bytes();
    let valid_shape = b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);

    if !valid_shape {
        return Err(CoreError::Validation(format!(
            "invalid calendar date '{s}': expected YYYY-MM-DD"
        )));
    }

    let year: i32 = s[0..4]
        .parse()
        .map_err(|_| CoreError::Validation(format!("invalid year in calendar date '{s}'")))?;
    let month: u32 = s[5..7]
        .parse()
        .map_err(|_| CoreError::Validation(format!("invalid month in calendar date '{s}'")))?;
    let day: u32 = s[8..10]
        .parse()
        .map_err(|_| CoreError::Validation(format!("invalid day in calendar date '{s}'")))?;

    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| CoreError::Validation(format!("non-existent calendar date '{s}'")))
}

fn parse_strict_time(time_str: &str, full_input: &str) -> CoreResult<(u32, u32)> {
    let b = time_str.as_bytes();
    let valid_hm = b.len() == 5
        && b[0..2].iter().all(u8::is_ascii_digit)
        && b[2] == b':'
        && b[3..5].iter().all(u8::is_ascii_digit);
    let valid_hms = b.len() == 8
        && b[0..2].iter().all(u8::is_ascii_digit)
        && b[2] == b':'
        && b[3..5].iter().all(u8::is_ascii_digit)
        && b[5] == b':'
        && b[6..8].iter().all(u8::is_ascii_digit);

    if !valid_hm && !valid_hms {
        return Err(CoreError::Validation(format!(
            "invalid local time in '{full_input}': expected HH:MM or HH:MM:SS"
        )));
    }

    let hour: u32 = time_str[0..2]
        .parse()
        .map_err(|_| CoreError::Validation(format!("invalid hour in '{full_input}'")))?;
    let minute: u32 = time_str[3..5]
        .parse()
        .map_err(|_| CoreError::Validation(format!("invalid minute in '{full_input}'")))?;
    let second: u32 = if valid_hms {
        time_str[6..8]
            .parse()
            .map_err(|_| CoreError::Validation(format!("invalid second in '{full_input}'")))?
    } else {
        0
    };

    if NaiveTime::from_hms_opt(hour, minute, second).is_none() {
        return Err(CoreError::Validation(format!(
            "out-of-range local time in '{full_input}'"
        )));
    }

    Ok((hour, minute))
}

impl fmt::Display for FloatingLocalDateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FloatingLocalDateTime {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FloatingLocalDateTime {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_datetime(s)
    }
}

impl Serialize for FloatingLocalDateTime {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FloatingLocalDateTime {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse_datetime(&raw).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_only_defer_defaults_to_midnight_and_due_defaults_to_23_59() {
        let defer = normalize_defer_at("2026-12-03").expect("valid defer date");
        let due = normalize_due_at("2026-12-03").expect("valid due date");

        assert_eq!(defer.as_str(), "2026-12-03T00:00");
        assert_eq!(defer.date_part(), "2026-12-03");
        assert_eq!(defer.time_part(), "00:00");

        assert_eq!(due.as_str(), "2026-12-03T23:59");
        assert_eq!(due.date_part(), "2026-12-03");
        assert_eq!(due.time_part(), "23:59");

        assert!(defer < due);
    }

    #[test]
    fn explicit_local_time_is_preserved_and_normalized() {
        let defer = normalize_defer_at("2026-12-03T09:15").expect("valid defer datetime");
        let due = normalize_due_at("2026-12-03 17:45").expect("space separator normalized");
        let with_secs =
            normalize_schedule_time("2028-02-29T18:30:00", ScheduleKind::Due).expect("leap day");

        assert_eq!(defer.as_str(), "2026-12-03T09:15");
        assert_eq!(due.as_str(), "2026-12-03T17:45");
        assert_eq!(with_secs.as_str(), "2028-02-29T18:30");
    }

    #[test]
    fn floating_local_time_rejects_timezones_and_invalid_dates() {
        assert!(normalize_defer_at("2026-12-03T09:00Z").is_err());
        assert!(normalize_due_at("2026-12-03T09:00+08:00").is_err());
        assert!(normalize_due_at("2026-12-03T09:00-05:00").is_err());
        assert!(normalize_defer_at("2026-02-30").is_err());
        assert!(normalize_due_at("2026-1-5").is_err());
        assert!(FloatingLocalDateTime::parse_datetime("2026-12-03").is_err());
    }

    #[test]
    fn utc_timestamp_normalizes_offsets_and_advances_monotonically() {
        let ts = UtcTimestamp::parse("2026-12-03T14:30:00+08:00").expect("valid RFC 3339");
        assert_eq!(ts.as_str(), "2026-12-03T06:30:00.000Z");

        // Floating local time without timezone must be rejected as a UTC audit timestamp.
        assert!(UtcTimestamp::parse("2026-12-03T06:30:00").is_err());

        let next = ts.advance_monotonically();
        assert!(next > ts);
        assert!(next.to_millis() > ts.to_millis());

        let future = UtcTimestamp::parse("2099-01-01T00:00:00.000Z").expect("valid future ts");
        let future_next = future.advance_monotonically();
        assert_eq!(future_next.to_millis(), future.to_millis() + 1);
    }

    #[test]
    fn floating_local_time_rejects_invalid_schedule_times() {
        for invalid in [
            "2026-12-03T25:99",
            "2026-12-03T24:00",
            "2026-12-03T12:60",
            "2026-02-29",
            "2026-02-29T10:00",
            "2026-12-03T23:59:60",
        ] {
            assert!(
                matches!(normalize_defer_at(invalid), Err(CoreError::Validation(_))),
                "expected defer rejection for '{invalid}'"
            );
            assert!(
                matches!(normalize_due_at(invalid), Err(CoreError::Validation(_))),
                "expected due rejection for '{invalid}'"
            );
        }
    }

    #[test]
    fn year_bounds_are_enforced_for_floating_and_utc_timestamps() {
        // FloatingLocalDateTime: years 0 and 9999 succeed and roundtrip safely via to_naive().
        let min_local = FloatingLocalDateTime::from_date_and_time(
            NaiveDate::from_ymd_opt(0, 1, 1).unwrap(),
            0,
            0,
        )
        .expect("year 0 should be accepted");
        assert_eq!(min_local.as_str(), "0000-01-01T00:00");
        assert_eq!(min_local.date_part(), "0000-01-01");
        assert_eq!(min_local.time_part(), "00:00");
        assert_eq!(min_local.to_naive().year(), 0);

        let max_local = FloatingLocalDateTime::from_date_and_time(
            NaiveDate::from_ymd_opt(9999, 12, 31).unwrap(),
            23,
            59,
        )
        .expect("year 9999 should be accepted");
        assert_eq!(max_local.as_str(), "9999-12-31T23:59");
        assert_eq!(max_local.to_naive().year(), 9999);

        // Years outside 0..=9999 must fail cleanly with Validation error.
        let neg_date = NaiveDate::from_ymd_opt(-1, 12, 31).unwrap();
        let high_date = NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap();
        assert!(matches!(
            FloatingLocalDateTime::from_date_and_time(neg_date, 12, 0),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            FloatingLocalDateTime::from_date_and_time(high_date, 12, 0),
            Err(CoreError::Validation(_))
        ));

        // UtcTimestamp: years 0 and 9999 succeed and roundtrip safely via to_datetime().
        let min_utc_dt = NaiveDate::from_ymd_opt(0, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let max_utc_dt = NaiveDate::from_ymd_opt(9999, 12, 31)
            .unwrap()
            .and_hms_milli_opt(23, 59, 59, 999)
            .unwrap()
            .and_utc();

        let min_utc = UtcTimestamp::from_datetime(min_utc_dt).expect("year 0 UTC accepted");
        assert_eq!(min_utc.as_str(), "0000-01-01T00:00:00.000Z");
        assert_eq!(min_utc.to_datetime(), min_utc_dt);

        let max_utc = UtcTimestamp::from_datetime(max_utc_dt).expect("year 9999 UTC accepted");
        assert_eq!(max_utc.as_str(), "9999-12-31T23:59:59.999Z");
        assert_eq!(max_utc.to_datetime(), max_utc_dt);
        // Advancing from max supported timestamp saturates without panicking.
        assert_eq!(max_utc.advance_monotonically(), max_utc);

        // Out-of-range DateTime / epoch millis / timezone rollover are rejected.
        let neg_utc_dt = neg_date
            .and_hms_milli_opt(23, 59, 59, 999)
            .unwrap()
            .and_utc();
        let high_utc_dt = high_date.and_hms_opt(0, 0, 0).unwrap().and_utc();
        assert!(matches!(
            UtcTimestamp::from_datetime(neg_utc_dt),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            UtcTimestamp::from_datetime(high_utc_dt),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            UtcTimestamp::from_millis(neg_utc_dt.timestamp_millis()),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            UtcTimestamp::from_millis(high_utc_dt.timestamp_millis()),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            UtcTimestamp::parse("9999-12-31T23:59:59.999-01:00"),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            UtcTimestamp::parse("0000-01-01T00:00:00.000+01:00"),
            Err(CoreError::Validation(_))
        ));
    }

    #[test]
    fn quick_offset_today_applies_default_time_or_preserves_custom_time() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();

        let defer_today =
            apply_quick_offset(None, today, ScheduleQuickOffset::Today, ScheduleKind::Defer)
                .unwrap();
        assert_eq!(defer_today.as_str(), "2026-12-03T00:00");

        let due_today =
            apply_quick_offset(None, today, ScheduleQuickOffset::Today, ScheduleKind::Due).unwrap();
        assert_eq!(due_today.as_str(), "2026-12-03T23:59");

        // Preserves explicit non-default custom time when rescheduling to Today.
        let custom = normalize_due_at("2026-12-10T14:30").unwrap();
        let moved_today = apply_quick_offset(
            Some(&custom),
            today,
            ScheduleQuickOffset::Today,
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(moved_today.as_str(), "2026-12-03T14:30");
    }

    #[test]
    fn quick_offset_advances_from_future_current_or_falls_back_to_today() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();

        // None -> starts from today with kind default time.
        let tomorrow_due = apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(tomorrow_due.as_str(), "2026-12-04T23:59");

        let next_week_defer = apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(next_week_defer.as_str(), "2026-12-10T00:00");

        // Past current date -> rebases on today, preserving custom HH:MM.
        let past_due = normalize_due_at("2026-11-20T09:45").unwrap();
        let rebased = apply_quick_offset(
            Some(&past_due),
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(rebased.as_str(), "2026-12-04T09:45");

        // Future current date -> advances from current date, preserving HH:MM.
        let future_due = normalize_due_at("2026-12-10T16:15").unwrap();
        let plus_day = apply_quick_offset(
            Some(&future_due),
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(plus_day.as_str(), "2026-12-11T16:15");

        let plus_week = apply_quick_offset(
            Some(&future_due),
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(plus_week.as_str(), "2026-12-17T16:15");
    }

    #[test]
    fn quick_offset_plus_months_clamps_month_end_for_common_and_leap_years() {
        // Common year: Jan 31 + 1 month -> Feb 28
        let jan31_2026 = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let feb_common = apply_quick_offset(
            None,
            jan31_2026,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(feb_common.as_str(), "2026-02-28T23:59");

        // Leap year: Jan 31 + 1 month -> Feb 29
        let jan31_2028 = NaiveDate::from_ymd_opt(2028, 1, 31).unwrap();
        let feb_leap = apply_quick_offset(
            None,
            jan31_2028,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(feb_leap.as_str(), "2028-02-29T00:00");

        // Leap day + 12 months -> Feb 28 of next year
        let leap_day_dt = normalize_due_at("2028-02-29T18:00").unwrap();
        let next_year = apply_quick_offset(
            Some(&leap_day_dt),
            NaiveDate::from_ymd_opt(2028, 2, 1).unwrap(),
            ScheduleQuickOffset::PlusMonths(12),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(next_year.as_str(), "2029-02-28T18:00");

        // March 31 + 1 month -> April 30
        let mar31 = NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let apr30 = apply_quick_offset(
            None,
            mar31,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(apr30.as_str(), "2026-04-30T23:59");
    }

    #[test]
    fn quick_offset_enforces_four_digit_year_bounds_and_overflow_safety() {
        let max_day = NaiveDate::from_ymd_opt(9999, 12, 31).unwrap();
        let min_day = NaiveDate::from_ymd_opt(0, 1, 1).unwrap();

        assert!(matches!(
            apply_quick_offset(
                None,
                max_day,
                ScheduleQuickOffset::PlusDays(1),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                max_day,
                ScheduleQuickOffset::PlusWeeks(1),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                max_day,
                ScheduleQuickOffset::PlusMonths(1),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                min_day,
                ScheduleQuickOffset::PlusDays(-1),
                ScheduleKind::Defer
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                ScheduleQuickOffset::PlusDays(i64::MAX),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                ScheduleQuickOffset::PlusWeeks(i64::MAX),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
        assert!(matches!(
            apply_quick_offset(
                None,
                NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
                ScheduleQuickOffset::PlusMonths(u32::MAX),
                ScheduleKind::Due
            ),
            Err(CoreError::Validation(_))
        ));
    }
}
