//! Time and schedule semantics for Fovea.
//!
//! Fovea strictly separates two categories of timestamps:
//! 1. **UTC audit timestamps** ([`UtcTimestamp`]): canonical ISO 8601 UTC strings with
//!    millisecond precision (`YYYY-MM-DDTHH:MM:SS.sssZ`), used for `created_at`,
//!    `modified_at`, `completed_at`, `dropped_at`, `deleted_at`, and `last_reviewed_at`.
//! 2. **Floating local schedule times** ([`FloatingLocalDateTime`]): timezone-less local
//!    wall-clock timestamps (`YYYY-MM-DDTHH:MM`), used for `defer_at`, `planned_at`, and
//!    `due_at`. Date-only inputs (`YYYY-MM-DD`) receive a default wall-clock time per
//!    [`ScheduleKind`]: the user's [`DefaultTimes`] preference where one is at hand, otherwise
//!    the factory defaults (`00:00` defer, `00:00` planned, `17:00` due).

use std::fmt;
use std::str::FromStr;

use chrono::{
    DateTime, Datelike, Months, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeDelta,
    Timelike, Utc, Weekday,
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
    /// Defer date (`defer_at`): date-only input defaults to `00:00` out of the box.
    Defer,
    /// Planned date (`planned_at`): date-only input defaults to `00:00` out of the box.
    Planned,
    /// Due date (`due_at`): date-only input defaults to `17:00` out of the box.
    Due,
}

impl ScheduleKind {
    /// All schedule kinds in display order (`推迟` / `计划` / `截止`).
    pub const ALL: [Self; 3] = [Self::Defer, Self::Planned, Self::Due];

    /// Returns the factory default `(hour, minute)` wall-clock time for date-only schedules.
    ///
    /// This is [`DefaultTimes::FACTORY`] for `self`; code that has the user's preference at hand
    /// should resolve through [`DefaultTimes::for_kind`] instead.
    pub const fn default_time(self) -> (u32, u32) {
        DefaultTimes::FACTORY.for_kind(self).hour_minute()
    }
}

/// Wall-clock time of day with minute precision (`HH:MM`), independent of any calendar date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeOfDay {
    hour: u8,
    minute: u8,
}

impl TimeOfDay {
    /// Start of day (`00:00`).
    pub const MIDNIGHT: Self = Self { hour: 0, minute: 0 };

    /// Creates a time of day, returning `None` unless `hour < 24` and `minute < 60`.
    pub const fn new(hour: u32, minute: u32) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self {
                hour: hour as u8,
                minute: minute as u8,
            })
        } else {
            None
        }
    }

    /// Parses a strict 24-hour `HH:MM` (or `H:MM`) time of day; a full-width colon is accepted.
    pub fn parse(input: &str) -> CoreResult<Self> {
        let trimmed = input.trim();
        let invalid = || {
            CoreError::Validation(format!(
                "invalid time of day '{trimmed}': expected 24-hour HH:MM"
            ))
        };
        let (h_str, m_str) = trimmed.split_once([':', '：']).ok_or_else(invalid)?;
        if !(1..=2).contains(&h_str.len())
            || m_str.len() != 2
            || !h_str.bytes().all(|b| b.is_ascii_digit())
            || !m_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid());
        }
        let hour: u32 = h_str.parse().map_err(|_| invalid())?;
        let minute: u32 = m_str.parse().map_err(|_| invalid())?;
        Self::new(hour, minute).ok_or_else(invalid)
    }

    /// Hour of day (`0..=23`).
    pub const fn hour(self) -> u32 {
        self.hour as u32
    }

    /// Minute of hour (`0..=59`).
    pub const fn minute(self) -> u32 {
        self.minute as u32
    }

    /// Returns `(hour, minute)`.
    pub const fn hour_minute(self) -> (u32, u32) {
        (self.hour as u32, self.minute as u32)
    }
}

impl fmt::Display for TimeOfDay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl FromStr for TimeOfDay {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for TimeOfDay {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TimeOfDay {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

/// Default wall-clock times added when only a date is entered, one per [`ScheduleKind`]
/// (OmniFocus "Default Time for Defer / Planned / Due Dates").
///
/// An explicit time typed by the user always wins; these apply only to date-only input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DefaultTimes {
    /// Default time for date-only defer dates.
    pub defer: TimeOfDay,
    /// Default time for date-only planned dates.
    pub planned: TimeOfDay,
    /// Default time for date-only due dates.
    pub due: TimeOfDay,
}

impl DefaultTimes {
    /// Factory defaults: defer `00:00`, planned `00:00`, due `17:00`.
    pub const FACTORY: Self = Self {
        defer: TimeOfDay::MIDNIGHT,
        planned: TimeOfDay::MIDNIGHT,
        due: TimeOfDay {
            hour: 17,
            minute: 0,
        },
    };

    /// Returns the default time for `kind`.
    pub const fn for_kind(&self, kind: ScheduleKind) -> TimeOfDay {
        match kind {
            ScheduleKind::Defer => self.defer,
            ScheduleKind::Planned => self.planned,
            ScheduleKind::Due => self.due,
        }
    }

    /// Returns a copy with the default time for `kind` replaced by `time`.
    pub const fn with_kind(mut self, kind: ScheduleKind, time: TimeOfDay) -> Self {
        match kind {
            ScheduleKind::Defer => self.defer = time,
            ScheduleKind::Planned => self.planned = time,
            ScheduleKind::Due => self.due = time,
        }
        self
    }

    /// Returns the [`DefaultClockPolicy`] that fills date-only `kind` input with this preference.
    pub const fn clock_policy(&self, kind: ScheduleKind) -> DefaultClockPolicy {
        DefaultClockPolicy::Fixed(self.for_kind(kind))
    }
}

impl Default for DefaultTimes {
    fn default() -> Self {
        Self::FACTORY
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

    /// Constructs a canonical floating local date-time from a calendar date and a [`TimeOfDay`].
    pub fn from_date_and_time_of_day(date: NaiveDate, time: TimeOfDay) -> CoreResult<Self> {
        Self::from_date_and_time(date, time.hour(), time.minute())
    }

    /// Parses a floating local date-time string.
    ///
    /// Supported formats:
    /// - `YYYY-MM-DD` (requires `default_kind`, which supplies its factory
    ///   [`ScheduleKind::default_time`])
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
                Some(kind) => kind.default_time(),
                None => {
                    return Err(CoreError::Validation(format!(
                        "date-only value '{trimmed}' requires a ScheduleKind to fill default time"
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
///   if `current` is `None`, the factory default time for `kind` is used
///   ([`ScheduleKind::default_time`]). Use [`apply_quick_offset_with_default`] to apply the
///   user's [`DefaultTimes`] preference instead.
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
    apply_quick_offset_with_default(current, today, offset, DefaultTimes::FACTORY.for_kind(kind))
}

/// Applies an inspector quick schedule adjustment exactly like [`apply_quick_offset`], except
/// that an empty field (`current == None`) receives `default_time` (typically
/// [`DefaultTimes::for_kind`] of the user's preference) rather than the factory default.
pub fn apply_quick_offset_with_default(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    offset: ScheduleQuickOffset,
    default_time: TimeOfDay,
) -> CoreResult<FloatingLocalDateTime> {
    let (hour, minute) = match current {
        Some(dt) => {
            let t = dt.time();
            (t.hour(), t.minute())
        }
        None => default_time.hour_minute(),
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
/// A date-only input (`YYYY-MM-DD`) defaults to the factory `00:00` local time.
pub fn normalize_defer_at(input: &str) -> CoreResult<FloatingLocalDateTime> {
    FloatingLocalDateTime::parse(input, Some(ScheduleKind::Defer))
}

/// Normalizes a user-supplied due schedule string to canonical `YYYY-MM-DDTHH:MM`.
///
/// A date-only input (`YYYY-MM-DD`) defaults to the factory `17:00` local time.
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

/// Default wall-clock policy applied by [`parse_smart_datetime`] when an expression
/// specifies a calendar date without an explicit time of day (and is not a relative
/// hour offset such as `+4h` or `3小时后`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefaultClockPolicy {
    /// Start of day (`00:00`), regardless of any configured default time.
    DeferStartOfDay,
    /// End of day (`23:59`), regardless of any configured default time.
    DueEndOfDay,
    /// Preserve an existing wall-clock time (normalized to minute precision).
    PreserveTime(NaiveTime),
    /// A fixed default time, typically one entry of the user's [`DefaultTimes`] preference
    /// (see [`DefaultTimes::clock_policy`]).
    Fixed(TimeOfDay),
}

impl DefaultClockPolicy {
    /// Returns the factory default clock policy for a [`ScheduleKind`] with no existing
    /// timestamp. Code that has the user's preference at hand should use
    /// [`DefaultTimes::clock_policy`] instead.
    pub const fn for_kind(kind: ScheduleKind) -> Self {
        DefaultTimes::FACTORY.clock_policy(kind)
    }

    /// Resolves the `(hour, minute)` wall-clock time implied by this policy.
    pub fn resolve_hour_minute(self) -> (u32, u32) {
        match self {
            Self::DeferStartOfDay => (0, 0),
            Self::DueEndOfDay => (23, 59),
            Self::PreserveTime(time) => (time.hour(), time.minute()),
            Self::Fixed(time) => time.hour_minute(),
        }
    }
}

/// Parses a natural-language, shorthand, relaxed numeric, or canonical floating local
/// date/time expression relative to `now`.
///
/// # Supported syntax
/// - **Canonical & relaxed numeric dates**: `YYYY-MM-DD`, `YYYY/M/D`, `YYYY-M-D`, `YYYY.M.D`,
///   and year-omitted `M/D` or `M-D` (resolved in `now.date().year()`).
/// - **Time-only inputs**: `HH:MM`, `H:MM`, `9am`, `6:30pm` (applied to `now.date()`).
/// - **Chinese natural expressions**:
///   - Days: `今天`/`今日`, `明天`/`明日`, `后天`, `大后天`, `昨天`/`昨日`
///   - Weekdays: `周一`..`周日` / `星期一`..`星期日`/`星期天` (strictly upcoming `1..=7` days),
///     `本周一`..`本周日` (current ISO week), `下周一`..`下周日` (next ISO week)
///   - Periods: `下周` (`+7d`), `下个月`/`下月` (month-end clamped), `月底`/`本月月底`,
///     `下月底`, `年底`
///   - Relative offsets: `+N天`/`N天后`, `+N周`/`N周后`, `+N个月`/`N月后`, `+N小时`/`N小时后`
/// - **English & GTD shorthands (case-insensitive)**:
///   - Days: `tod`/`today`, `tmr`/`tom`/`tomorrow`, `yd`/`yesterday`
///   - Weekdays: `mon`..`sun` (strictly upcoming `1..=7` days; if today is already that weekday,
///     advances by 7 days), `this <weekday>` (current ISO week), `next <weekday>` (next ISO week)
///   - Periods: `nw`/`next week`, `nm`/`next month`, `eow` (Sunday of current ISO week),
///     `eom` (last day of current month), `eoy` (`YYYY-12-31`)
///   - Relative offsets: `+Nd`/`Nd`, `+Nw`/`Nw`, `+Nm`/`Nm`, `+Nh`/`Nh`
/// - **Optional trailing wall-clock time**: any date expression may be followed by whitespace
///   (or `T` for numeric dates) and a time token such as `18:00`, `9:30`, `9am`, or `6:30pm`.
///   Relative hour offsets (`+4h`, `4h`, `+2小时`, `2小时后`) directly add hours to `now`
///   and are never overridden by `clock_policy`.
pub fn parse_smart_datetime(
    input: &str,
    now: NaiveDateTime,
    clock_policy: DefaultClockPolicy,
) -> CoreResult<FloatingLocalDateTime> {
    let normalized = normalize_smart_input(input);
    if normalized.is_empty() {
        return Err(CoreError::Validation(
            "smart date-time input must not be empty".to_string(),
        ));
    }

    // 1. Relative hour offsets (+Nh, Nh, +N小时, N小时后) shift `now` directly.
    if let Some(hour_result) = parse_relative_hour_offset(&normalized, now) {
        return hour_result;
    }

    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return Err(CoreError::Validation(
            "smart date-time input must not be empty".to_string(),
        ));
    }

    // 2. Standalone wall-clock time (`HH:MM`, `H:MM`, `9am`, `6:30pm`, `9 am`) applies to today.
    if tokens.len() == 1
        && let Some((hour, minute)) = parse_time_token(tokens[0])
    {
        return FloatingLocalDateTime::from_date_and_time(now.date(), hour, minute);
    }
    if tokens.len() == 2
        && (tokens[1].eq_ignore_ascii_case("am") || tokens[1].eq_ignore_ascii_case("pm"))
    {
        let merged = format!("{}{}", tokens[0], tokens[1]);
        if let Some((hour, minute)) = parse_time_token(&merged) {
            return FloatingLocalDateTime::from_date_and_time(now.date(), hour, minute);
        }
    }

    // 3. Single-token ISO `T`-separated numeric date-time (e.g. `2026-12-10T14:30`).
    if tokens.len() == 1
        && tokens[0].as_bytes().first().is_some_and(u8::is_ascii_digit)
        && let Some(t_idx) = tokens[0].find(['T', 't'])
    {
        let date_part = &tokens[0][..t_idx];
        let time_part = &tokens[0][t_idx + 1..];
        let date = parse_numeric_date(date_part, now.date()).ok_or_else(|| {
            CoreError::Validation(format!("invalid date in smart input '{normalized}'"))
        })??;
        let (hour, minute) = parse_time_token(time_part).ok_or_else(|| {
            CoreError::Validation(format!("invalid local time in smart input '{normalized}'"))
        })?;
        return FloatingLocalDateTime::from_date_and_time(date, hour, minute);
    }

    // 4. Optional trailing time suffix after a date expression.
    let (date_tokens, explicit_time) = split_trailing_time(&tokens);
    let date = parse_date_expression(date_tokens, now.date(), &normalized)?;
    let (hour, minute) = explicit_time.unwrap_or_else(|| clock_policy.resolve_hour_minute());
    FloatingLocalDateTime::from_date_and_time(date, hour, minute)
}

/// Formats a parsed local schedule timestamp into a concise Chinese live-preview label
/// suitable for rendering beneath schedule input fields (e.g. `"→ 2026-12-11 周五 18:00"`).
pub fn format_smart_datetime_preview(parsed: NaiveDateTime, now: NaiveDateTime) -> String {
    let _ = now;
    let weekday = chinese_weekday_short(parsed.weekday());
    format!(
        "→ {} {} {:02}:{:02}",
        parsed.format("%Y-%m-%d"),
        weekday,
        parsed.hour(),
        parsed.minute(),
    )
}

const fn chinese_weekday_short(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

fn normalize_smart_input(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.trim().chars() {
        match ch {
            '\u{3000}' => out.push(' '),
            '：' => out.push(':'),
            '＋' => out.push('+'),
            '／' => out.push('/'),
            other => out.push(other),
        }
    }
    out.trim().to_string()
}

fn split_trailing_time<'a>(tokens: &'a [&'a str]) -> (&'a [&'a str], Option<(u32, u32)>) {
    let len = tokens.len();
    if len >= 3
        && (tokens[len - 1].eq_ignore_ascii_case("am")
            || tokens[len - 1].eq_ignore_ascii_case("pm"))
    {
        let merged = format!("{}{}", tokens[len - 2], tokens[len - 1]);
        if let Some(hm) = parse_time_token(&merged) {
            return (&tokens[..len - 2], Some(hm));
        }
    }
    if len >= 2
        && let Some(hm) = parse_time_token(tokens[len - 1])
    {
        return (&tokens[..len - 1], Some(hm));
    }
    (tokens, None)
}

fn parse_time_token(token: &str) -> Option<(u32, u32)> {
    let trimmed = token.trim();
    if trimmed.is_empty()
        || trimmed.contains('+')
        || trimmed.contains('-')
        || trimmed.contains('Z')
        || trimmed.contains('z')
    {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("am") || lower.ends_with("pm") {
        let is_pm = lower.ends_with("pm");
        let core = &lower[..lower.len() - 2];
        if core.is_empty() {
            return None;
        }
        let (hour12, minute) = if let Some((h_str, m_str)) = core.split_once(':') {
            if !(1..=2).contains(&h_str.len())
                || m_str.len() != 2
                || !h_str.bytes().all(|b| b.is_ascii_digit())
                || !m_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            (h_str.parse::<u32>().ok()?, m_str.parse::<u32>().ok()?)
        } else {
            if !(1..=2).contains(&core.len()) || !core.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (core.parse::<u32>().ok()?, 0)
        };

        if !(1..=12).contains(&hour12) || minute >= 60 {
            return None;
        }
        let hour24 = match (hour12, is_pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, false) => h,
            (h, true) => h + 12,
        };
        return Some((hour24, minute));
    }

    let mut parts = trimmed.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let s_opt = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if !(1..=2).contains(&h_str.len())
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u32 = h_str.parse().ok()?;
    let minute: u32 = m_str.parse().ok()?;
    let second: u32 = if let Some(s_str) = s_opt {
        if s_str.len() != 2 || !s_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s_str.parse().ok()?
    } else {
        0
    };
    NaiveTime::from_hms_opt(hour, minute, second)?;
    Some((hour, minute))
}

fn parse_relative_hour_offset(
    normalized: &str,
    now: NaiveDateTime,
) -> Option<CoreResult<FloatingLocalDateTime>> {
    let compact: String = normalized
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();

    let digits = if let Some(rest) = compact.strip_prefix('+') {
        rest.strip_suffix("小时后")
            .or_else(|| rest.strip_suffix("小时"))
            .or_else(|| rest.strip_suffix('h'))
    } else {
        compact
            .strip_suffix("小时后")
            .or_else(|| compact.strip_suffix('h'))
    }?;

    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let hours: i64 = match digits.parse() {
        Ok(v) => v,
        Err(_) => {
            return Some(Err(CoreError::Validation(format!(
                "relative hour offset out of range in '{normalized}'"
            ))));
        }
    };
    let delta = match TimeDelta::try_hours(hours) {
        Some(d) => d,
        None => {
            return Some(Err(CoreError::Validation(format!(
                "relative hour offset out of range in '{normalized}'"
            ))));
        }
    };
    let target = match now.checked_add_signed(delta) {
        Some(dt) => dt,
        None => {
            return Some(Err(CoreError::Validation(format!(
                "date-time overflow applying +{hours} hours to {now}"
            ))));
        }
    };
    Some(FloatingLocalDateTime::from_date_and_time(
        target.date(),
        target.hour(),
        target.minute(),
    ))
}

fn parse_date_expression(
    tokens: &[&str],
    today: NaiveDate,
    full_input: &str,
) -> CoreResult<NaiveDate> {
    if tokens.is_empty() {
        return Err(CoreError::Validation(format!(
            "missing date expression in '{full_input}'"
        )));
    }

    // Single-token numeric date (`YYYY-MM-DD`, `YYYY/M/D`, `YYYY-M-D`, `YYYY.M.D`, `M/D`, `M-D`).
    if tokens.len() == 1
        && let Some(numeric_result) = parse_numeric_date(tokens[0], today)
    {
        return numeric_result;
    }

    // Two-word English expressions (`next week`, `next month`, `next <weekday>`, `this <weekday>`).
    if tokens.len() == 2 {
        let first = tokens[0].to_ascii_lowercase();
        let second = tokens[1].to_ascii_lowercase();
        if first == "next" {
            if second == "week" {
                return add_days_checked(today, 7);
            }
            if second == "month" {
                return add_months_checked(today, 1);
            }
            if let Some(wd) = parse_en_weekday(&second) {
                return next_week_weekday(today, wd);
            }
        } else if first == "this"
            && let Some(wd) = parse_en_weekday(&second)
        {
            return this_week_weekday(today, wd);
        }
    }

    // Compact expression (handles Chinese terms with optional spaces, e.g. `+3 天`, `2 个月后`).
    let compact: String = tokens
        .iter()
        .flat_map(|t| t.chars())
        .map(|c| c.to_ascii_lowercase())
        .collect();

    if let Some(date) = parse_chinese_date_keyword(&compact, today) {
        return date;
    }
    if let Some(date) = parse_chinese_relative_date_offset(&compact, today, full_input) {
        return date;
    }

    if tokens.len() == 1 {
        let lower = tokens[0].to_ascii_lowercase();
        if let Some(date) = parse_english_date_keyword(&lower, today) {
            return date;
        }
        if let Some(date) = parse_english_relative_date_offset(&lower, today, full_input) {
            return date;
        }
    }

    Err(CoreError::Validation(format!(
        "unrecognized date expression '{full_input}'"
    )))
}

fn parse_numeric_date(token: &str, today: NaiveDate) -> Option<CoreResult<NaiveDate>> {
    let sep = if token.contains('-') {
        '-'
    } else if token.contains('/') {
        '/'
    } else if token.contains('.') {
        '.'
    } else {
        return None;
    };

    // Reject mixed separators (e.g. `2026-12/5`).
    if (sep != '-' && token.contains('-'))
        || (sep != '/' && token.contains('/'))
        || (sep != '.' && token.contains('.'))
    {
        return None;
    }

    let parts: Vec<&str> = token.split(sep).collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }

    match parts.as_slice() {
        [y_str, m_str, d_str] => {
            if y_str.len() != 4
                || !(1..=2).contains(&m_str.len())
                || !(1..=2).contains(&d_str.len())
            {
                return Some(Err(CoreError::Validation(format!(
                    "invalid numeric calendar date '{token}'"
                ))));
            }
            let year: i32 = match y_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Some(Err(CoreError::Validation(format!(
                        "invalid year in date '{token}'"
                    ))));
                }
            };
            if let Err(err) = validate_year(year) {
                return Some(Err(err));
            }
            let month: u32 = match m_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Some(Err(CoreError::Validation(format!(
                        "invalid month in date '{token}'"
                    ))));
                }
            };
            let day: u32 = match d_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Some(Err(CoreError::Validation(format!(
                        "invalid day in date '{token}'"
                    ))));
                }
            };
            Some(NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| {
                CoreError::Validation(format!("non-existent calendar date '{token}'"))
            }))
        }
        [m_str, d_str] if sep == '/' || sep == '-' => {
            if !(1..=2).contains(&m_str.len()) || !(1..=2).contains(&d_str.len()) {
                return Some(Err(CoreError::Validation(format!(
                    "invalid month/day date '{token}'"
                ))));
            }
            let month: u32 = match m_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Some(Err(CoreError::Validation(format!(
                        "invalid month in date '{token}'"
                    ))));
                }
            };
            let day: u32 = match d_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return Some(Err(CoreError::Validation(format!(
                        "invalid day in date '{token}'"
                    ))));
                }
            };
            Some(
                NaiveDate::from_ymd_opt(today.year(), month, day).ok_or_else(|| {
                    CoreError::Validation(format!("non-existent calendar date '{token}'"))
                }),
            )
        }
        _ => None,
    }
}

fn parse_chinese_date_keyword(compact: &str, today: NaiveDate) -> Option<CoreResult<NaiveDate>> {
    match compact {
        "今天" | "今日" => return Some(Ok(today)),
        "明天" | "明日" => return Some(add_days_checked(today, 1)),
        "后天" => return Some(add_days_checked(today, 2)),
        "大后天" => return Some(add_days_checked(today, 3)),
        "昨天" | "昨日" => return Some(add_days_checked(today, -1)),
        "下周" | "下星期" => return Some(add_days_checked(today, 7)),
        "下个月" | "下月" => return Some(add_months_checked(today, 1)),
        "月底" | "本月月底" | "本月底" => {
            return Some(end_of_month(today.year(), today.month()));
        }
        "下月底" | "下个月底" => return Some(next_month_end(today)),
        "年底" | "本年底" | "今年底" => {
            return Some(
                NaiveDate::from_ymd_opt(today.year(), 12, 31).ok_or_else(|| {
                    CoreError::Validation(format!("invalid year end for {}", today.year()))
                }),
            );
        }
        _ => {}
    }

    if let Some(rest) = compact
        .strip_prefix("本周")
        .or_else(|| compact.strip_prefix("本星期"))
        && let Some(wd) = parse_zh_weekday_char(rest)
    {
        return Some(this_week_weekday(today, wd));
    }

    if let Some(rest) = compact
        .strip_prefix("下周")
        .or_else(|| compact.strip_prefix("下星期"))
        && let Some(wd) = parse_zh_weekday_char(rest)
    {
        return Some(next_week_weekday(today, wd));
    }

    if let Some(rest) = compact
        .strip_prefix("周")
        .or_else(|| compact.strip_prefix("星期"))
        && let Some(wd) = parse_zh_weekday_char(rest)
    {
        return Some(upcoming_weekday(today, wd));
    }

    None
}

fn parse_chinese_relative_date_offset(
    compact: &str,
    today: NaiveDate,
    full_input: &str,
) -> Option<CoreResult<NaiveDate>> {
    let (has_plus, body) = match compact.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, compact),
    };

    enum Unit {
        Days,
        Weeks,
        Months,
    }

    let (digits, unit) = if let Some(d) = body.strip_suffix("天后") {
        (d, Unit::Days)
    } else if has_plus && let Some(d) = body.strip_suffix('天') {
        (d, Unit::Days)
    } else if let Some(d) = body
        .strip_suffix("周后")
        .or_else(|| body.strip_suffix("星期后"))
    {
        (d, Unit::Weeks)
    } else if has_plus
        && let Some(d) = body
            .strip_suffix('周')
            .or_else(|| body.strip_suffix("星期"))
    {
        (d, Unit::Weeks)
    } else if let Some(d) = body
        .strip_suffix("个月后")
        .or_else(|| body.strip_suffix("月后"))
    {
        (d, Unit::Months)
    } else if has_plus
        && let Some(d) = body
            .strip_suffix("个月")
            .or_else(|| body.strip_suffix('月'))
    {
        (d, Unit::Months)
    } else {
        return None;
    };

    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    Some(match unit {
        Unit::Days => digits
            .parse::<i64>()
            .map_err(|_| {
                CoreError::Validation(format!("day offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_days_checked(today, n)),
        Unit::Weeks => digits
            .parse::<i64>()
            .map_err(|_| {
                CoreError::Validation(format!("week offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_weeks_checked(today, n)),
        Unit::Months => digits
            .parse::<u32>()
            .map_err(|_| {
                CoreError::Validation(format!("month offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_months_checked(today, n)),
    })
}

fn parse_english_date_keyword(lower: &str, today: NaiveDate) -> Option<CoreResult<NaiveDate>> {
    match lower {
        "tod" | "today" => return Some(Ok(today)),
        "tmr" | "tom" | "tomorrow" => return Some(add_days_checked(today, 1)),
        "yd" | "yest" | "yesterday" => return Some(add_days_checked(today, -1)),
        "nw" => return Some(add_days_checked(today, 7)),
        "nm" => return Some(add_months_checked(today, 1)),
        "eow" => return Some(this_week_weekday(today, Weekday::Sun)),
        "eom" => return Some(end_of_month(today.year(), today.month())),
        "eoy" => {
            return Some(
                NaiveDate::from_ymd_opt(today.year(), 12, 31).ok_or_else(|| {
                    CoreError::Validation(format!("invalid year end for {}", today.year()))
                }),
            );
        }
        _ => {}
    }

    parse_en_weekday(lower).map(|wd| upcoming_weekday(today, wd))
}

fn parse_english_relative_date_offset(
    lower: &str,
    today: NaiveDate,
    full_input: &str,
) -> Option<CoreResult<NaiveDate>> {
    let body = lower.strip_prefix('+').unwrap_or(lower);
    let (digits, unit) = if let Some(d) = body.strip_suffix('d') {
        (d, 'd')
    } else if let Some(d) = body.strip_suffix('w') {
        (d, 'w')
    } else {
        (body.strip_suffix('m')?, 'm')
    };

    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    Some(match unit {
        'd' => digits
            .parse::<i64>()
            .map_err(|_| {
                CoreError::Validation(format!("day offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_days_checked(today, n)),
        'w' => digits
            .parse::<i64>()
            .map_err(|_| {
                CoreError::Validation(format!("week offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_weeks_checked(today, n)),
        'm' => digits
            .parse::<u32>()
            .map_err(|_| {
                CoreError::Validation(format!("month offset out of range in '{full_input}'"))
            })
            .and_then(|n| add_months_checked(today, n)),
        _ => unreachable!(),
    })
}

fn parse_zh_weekday_char(s: &str) -> Option<Weekday> {
    match s {
        "一" => Some(Weekday::Mon),
        "二" => Some(Weekday::Tue),
        "三" => Some(Weekday::Wed),
        "四" => Some(Weekday::Thu),
        "五" => Some(Weekday::Fri),
        "六" => Some(Weekday::Sat),
        "日" | "天" => Some(Weekday::Sun),
        _ => None,
    }
}

fn parse_en_weekday(s: &str) -> Option<Weekday> {
    match s {
        "mon" | "monday" => Some(Weekday::Mon),
        "tue" | "tues" | "tuesday" => Some(Weekday::Tue),
        "wed" | "wednesday" => Some(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" => Some(Weekday::Thu),
        "fri" | "friday" => Some(Weekday::Fri),
        "sat" | "saturday" => Some(Weekday::Sat),
        "sun" | "sunday" => Some(Weekday::Sun),
        _ => None,
    }
}

fn add_days_checked(base: NaiveDate, days: i64) -> CoreResult<NaiveDate> {
    let delta = TimeDelta::try_days(days)
        .ok_or_else(|| CoreError::Validation(format!("day offset out of range: {days}")))?;
    let date = base.checked_add_signed(delta).ok_or_else(|| {
        CoreError::Validation(format!("date overflow applying +{days} days to {base}"))
    })?;
    validate_year(date.year())?;
    Ok(date)
}

fn add_weeks_checked(base: NaiveDate, weeks: i64) -> CoreResult<NaiveDate> {
    let delta = TimeDelta::try_weeks(weeks)
        .ok_or_else(|| CoreError::Validation(format!("week offset out of range: {weeks}")))?;
    let date = base.checked_add_signed(delta).ok_or_else(|| {
        CoreError::Validation(format!("date overflow applying +{weeks} weeks to {base}"))
    })?;
    validate_year(date.year())?;
    Ok(date)
}

fn add_months_checked(base: NaiveDate, months: u32) -> CoreResult<NaiveDate> {
    let date = base
        .checked_add_months(Months::new(months))
        .ok_or_else(|| {
            CoreError::Validation(format!("date overflow applying +{months} months to {base}"))
        })?;
    validate_year(date.year())?;
    Ok(date)
}

fn end_of_month(year: i32, month: u32) -> CoreResult<NaiveDate> {
    validate_year(year)?;
    let day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if is_leap { 29 } else { 28 }
        }
        _ => {
            return Err(CoreError::Validation(format!(
                "invalid calendar month: {month}"
            )));
        }
    };
    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| CoreError::Validation(format!("invalid month end {year:04}-{month:02}")))
}

fn next_month_end(today: NaiveDate) -> CoreResult<NaiveDate> {
    let first_of_this_month = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)
        .ok_or_else(|| CoreError::Validation(format!("invalid month start for {today}")))?;
    let first_of_next_month = add_months_checked(first_of_this_month, 1)?;
    end_of_month(first_of_next_month.year(), first_of_next_month.month())
}

fn this_week_monday(today: NaiveDate) -> CoreResult<NaiveDate> {
    let offset = i64::from(today.weekday().num_days_from_monday());
    let delta = TimeDelta::try_days(offset)
        .ok_or_else(|| CoreError::Validation("weekday offset overflow".to_string()))?;
    let monday = today.checked_sub_signed(delta).ok_or_else(|| {
        CoreError::Validation(format!("date underflow computing week of {today}"))
    })?;
    validate_year(monday.year())?;
    Ok(monday)
}

fn this_week_weekday(today: NaiveDate, target: Weekday) -> CoreResult<NaiveDate> {
    let monday = this_week_monday(today)?;
    add_days_checked(monday, i64::from(target.num_days_from_monday()))
}

fn next_week_weekday(today: NaiveDate, target: Weekday) -> CoreResult<NaiveDate> {
    let monday = this_week_monday(today)?;
    add_days_checked(monday, 7 + i64::from(target.num_days_from_monday()))
}

fn upcoming_weekday(today: NaiveDate, target: Weekday) -> CoreResult<NaiveDate> {
    let today_idx = i64::from(today.weekday().num_days_from_monday());
    let target_idx = i64::from(target.num_days_from_monday());
    let delta = (target_idx - today_idx).rem_euclid(7);
    let days = if delta == 0 { 7 } else { delta };
    add_days_checked(today, days)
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
    fn date_only_input_uses_the_factory_default_time_of_each_kind() {
        let defer = normalize_defer_at("2026-12-03").expect("valid defer date");
        let planned = normalize_schedule_time("2026-12-03", ScheduleKind::Planned)
            .expect("valid planned date");
        let due = normalize_due_at("2026-12-03").expect("valid due date");

        assert_eq!(defer.as_str(), "2026-12-03T00:00");
        assert_eq!(defer.date_part(), "2026-12-03");
        assert_eq!(defer.time_part(), "00:00");

        assert_eq!(planned.as_str(), "2026-12-03T00:00");

        assert_eq!(due.as_str(), "2026-12-03T17:00");
        assert_eq!(due.date_part(), "2026-12-03");
        assert_eq!(due.time_part(), "17:00");

        assert!(defer < due);

        assert_eq!(ScheduleKind::Defer.default_time(), (0, 0));
        assert_eq!(ScheduleKind::Planned.default_time(), (0, 0));
        assert_eq!(ScheduleKind::Due.default_time(), (17, 0));
        assert!(matches!(
            FloatingLocalDateTime::parse("2026-12-03", None),
            Err(CoreError::Validation(_))
        ));
    }

    #[test]
    fn time_of_day_validates_parses_orders_and_round_trips_through_serde() {
        assert_eq!(TimeOfDay::new(0, 0), Some(TimeOfDay::MIDNIGHT));
        assert_eq!(TimeOfDay::new(23, 59).unwrap().hour_minute(), (23, 59));
        assert_eq!(TimeOfDay::new(24, 0), None);
        assert_eq!(TimeOfDay::new(12, 60), None);

        let nine_thirty = TimeOfDay::parse(" 9:30 ").expect("single-digit hour");
        assert_eq!((nine_thirty.hour(), nine_thirty.minute()), (9, 30));
        assert_eq!(nine_thirty.to_string(), "09:30");
        assert_eq!("17:00".parse::<TimeOfDay>().unwrap().to_string(), "17:00");
        assert_eq!(TimeOfDay::parse("18：05").unwrap().to_string(), "18:05");
        assert!(TimeOfDay::parse("08:00").unwrap() < TimeOfDay::parse("17:00").unwrap());

        for invalid in [
            "", "17", "1700", "24:00", "12:60", "7:5", "007:00", "-1:00", "+7:00", "17:00:00",
            "5pm", "ab:cd", "17:0x", "17 :00",
        ] {
            assert!(
                matches!(TimeOfDay::parse(invalid), Err(CoreError::Validation(_))),
                "time of day must be rejected: {invalid:?}"
            );
        }

        let json = serde_json::to_string(&nine_thirty).unwrap();
        assert_eq!(json, "\"09:30\"");
        assert_eq!(
            serde_json::from_str::<TimeOfDay>(&json).unwrap(),
            nine_thirty
        );
        assert!(serde_json::from_str::<TimeOfDay>("\"25:00\"").is_err());
        assert!(serde_json::from_str::<TimeOfDay>("930").is_err());
    }

    #[test]
    fn default_times_factory_values_per_kind_lookup_and_serde_shape() {
        let factory = DefaultTimes::default();
        assert_eq!(factory, DefaultTimes::FACTORY);
        assert_eq!(factory.defer.to_string(), "00:00");
        assert_eq!(factory.planned.to_string(), "00:00");
        assert_eq!(factory.due.to_string(), "17:00");
        for kind in ScheduleKind::ALL {
            assert_eq!(factory.for_kind(kind).hour_minute(), kind.default_time());
            assert_eq!(
                DefaultClockPolicy::for_kind(kind).resolve_hour_minute(),
                kind.default_time()
            );
        }

        let custom = factory
            .with_kind(ScheduleKind::Defer, TimeOfDay::new(8, 0).unwrap())
            .with_kind(ScheduleKind::Planned, TimeOfDay::new(9, 30).unwrap())
            .with_kind(ScheduleKind::Due, TimeOfDay::new(18, 45).unwrap());
        assert_eq!(custom.for_kind(ScheduleKind::Defer).to_string(), "08:00");
        assert_eq!(custom.for_kind(ScheduleKind::Planned).to_string(), "09:30");
        assert_eq!(custom.for_kind(ScheduleKind::Due).to_string(), "18:45");
        assert_eq!(factory, DefaultTimes::FACTORY, "with_kind must not mutate");

        let json = serde_json::to_string(&custom).unwrap();
        assert_eq!(json, r#"{"defer":"08:00","planned":"09:30","due":"18:45"}"#);
        assert_eq!(serde_json::from_str::<DefaultTimes>(&json).unwrap(), custom);
    }

    #[test]
    fn configured_default_times_fill_date_only_input_for_each_kind() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let times = DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 30).unwrap(),
            due: TimeOfDay::new(18, 45).unwrap(),
        };
        let expectations = [
            (ScheduleKind::Defer, "08:00"),
            (ScheduleKind::Planned, "09:30"),
            (ScheduleKind::Due, "18:45"),
        ];

        for (kind, time) in expectations {
            let policy = times.clock_policy(kind);
            // Natural-language, relaxed numeric, relative, and canonical date-only input.
            for (expr, date) in [
                ("明天", "2026-12-09"),
                ("12/20", "2026-12-20"),
                ("+3d", "2026-12-11"),
                ("2026-12-20", "2026-12-20"),
                ("下周一", "2026-12-14"),
                ("eom", "2026-12-31"),
            ] {
                assert_eq!(
                    parse_smart_datetime(expr, now, policy).unwrap().as_str(),
                    format!("{date}T{time}"),
                    "{kind:?} date-only input {expr:?} must use the configured default"
                );
            }

            // An explicit time always wins over the configured default.
            for (expr, expected) in [
                ("明天 07:15", "2026-12-09T07:15"),
                ("12/20 9am", "2026-12-20T09:00"),
                ("2026-12-20T23:59", "2026-12-20T23:59"),
                ("2026-12-20 00:00", "2026-12-20T00:00"),
                ("21:10", "2026-12-08T21:10"),
                ("+4h", "2026-12-08T14:00"),
            ] {
                assert_eq!(
                    parse_smart_datetime(expr, now, policy).unwrap().as_str(),
                    expected,
                    "{kind:?} explicit time in {expr:?} must be preserved"
                );
            }

            // Quick-shift buttons on an empty field use the configured default...
            let today = now.date();
            assert_eq!(
                apply_quick_offset_with_default(
                    None,
                    today,
                    ScheduleQuickOffset::PlusDays(1),
                    times.for_kind(kind),
                )
                .unwrap()
                .as_str(),
                format!("2026-12-09T{time}")
            );
            // ...while an existing value keeps its own time.
            let existing = FloatingLocalDateTime::parse_datetime("2026-12-10T06:05").unwrap();
            assert_eq!(
                apply_quick_offset_with_default(
                    Some(&existing),
                    today,
                    ScheduleQuickOffset::PlusWeeks(1),
                    times.for_kind(kind),
                )
                .unwrap()
                .as_str(),
                "2026-12-17T06:05"
            );
            assert_eq!(
                FloatingLocalDateTime::from_date_and_time_of_day(today, times.for_kind(kind))
                    .unwrap()
                    .as_str(),
                format!("2026-12-08T{time}")
            );
        }

        // The named start/end-of-day policies stay independent of any configured default.
        assert_eq!(
            parse_smart_datetime("明天", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T23:59"
        );
        assert_eq!(
            parse_smart_datetime("明天", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T00:00"
        );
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
        assert_eq!(due_today.as_str(), "2026-12-03T17:00");

        let planned_today = apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::Today,
            ScheduleKind::Planned,
        )
        .unwrap();
        assert_eq!(planned_today.as_str(), "2026-12-03T00:00");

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
        assert_eq!(tomorrow_due.as_str(), "2026-12-04T17:00");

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
        assert_eq!(feb_common.as_str(), "2026-02-28T17:00");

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
        assert_eq!(apr30.as_str(), "2026-04-30T17:00");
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

    fn sample_now_tue() -> NaiveDateTime {
        // Tuesday, 2026-12-08 10:15:30
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 30)
            .unwrap()
    }

    #[test]
    fn smart_parse_accepts_canonical_and_relaxed_numeric_dates() {
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("2026-12-15", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T00:00"
        );
        assert_eq!(
            parse_smart_datetime("2026/12/5", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-05T23:59"
        );
        assert_eq!(
            parse_smart_datetime("2026-1-5", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-01-05T00:00"
        );
        assert_eq!(
            parse_smart_datetime("2026.5.9 8:05", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-05-09T08:05"
        );
        assert_eq!(
            parse_smart_datetime("2026-12-10T14:30:45", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-10T14:30"
        );
    }

    #[test]
    fn smart_parse_accepts_year_omitted_month_day_and_leap_day_checks() {
        let now_2026 = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("12/15", now_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T23:59"
        );
        assert_eq!(
            parse_smart_datetime("5-20", now_2026, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-05-20T00:00"
        );
        assert_eq!(
            parse_smart_datetime("12/20 08:15", now_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-20T08:15"
        );
        assert_eq!(
            parse_smart_datetime("5-20 9am", now_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-05-20T09:00"
        );
        assert!(parse_smart_datetime("2/29", now_2026, DefaultClockPolicy::DueEndOfDay).is_err());

        let now_2028 = NaiveDate::from_ymd_opt(2028, 1, 10)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("2/29", now_2028, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2028-02-29T23:59"
        );
    }

    #[test]
    fn smart_parse_time_only_inputs_apply_to_today() {
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("18:00", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T18:00"
        );
        assert_eq!(
            parse_smart_datetime("9:05", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T09:05"
        );
        assert_eq!(
            parse_smart_datetime("9am", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T09:00"
        );
        assert_eq!(
            parse_smart_datetime("6:30pm", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T18:30"
        );
        assert_eq!(
            parse_smart_datetime("12am", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T00:00"
        );
        assert_eq!(
            parse_smart_datetime("12pm", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T12:00"
        );
        assert_eq!(
            parse_smart_datetime("9 am", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T09:00"
        );
    }

    #[test]
    fn smart_parse_chinese_relative_day_keywords() {
        let now = sample_now_tue();
        for (expr, expected) in [
            ("今天", "2026-12-08T23:59"),
            ("今日", "2026-12-08T23:59"),
            ("明天", "2026-12-09T23:59"),
            ("明日", "2026-12-09T23:59"),
            ("后天", "2026-12-10T23:59"),
            ("大后天", "2026-12-11T23:59"),
            ("昨天", "2026-12-07T23:59"),
            ("昨日", "2026-12-07T23:59"),
        ] {
            assert_eq!(
                parse_smart_datetime(expr, now, DefaultClockPolicy::DueEndOfDay)
                    .unwrap()
                    .as_str(),
                expected,
                "failed for '{expr}'"
            );
        }
    }

    #[test]
    fn smart_parse_chinese_bare_weekdays_strictly_upcoming() {
        // Anchor: Tuesday 2026-12-08
        let now = sample_now_tue();
        for (expr, expected) in [
            ("周三", "2026-12-09T00:00"),
            ("星期三", "2026-12-09T00:00"),
            ("周五", "2026-12-11T00:00"),
            ("周日", "2026-12-13T00:00"),
            ("星期日", "2026-12-13T00:00"),
            ("星期天", "2026-12-13T00:00"),
            ("周一", "2026-12-14T00:00"),
            // Same weekday as today -> strictly next week (+7d)
            ("周二", "2026-12-15T00:00"),
            ("星期二", "2026-12-15T00:00"),
        ] {
            assert_eq!(
                parse_smart_datetime(expr, now, DefaultClockPolicy::DeferStartOfDay)
                    .unwrap()
                    .as_str(),
                expected,
                "failed for '{expr}'"
            );
        }
    }

    #[test]
    fn smart_parse_chinese_this_week_and_next_week_weekdays() {
        // Anchor: Tuesday 2026-12-08 (ISO week: Mon 2026-12-07 .. Sun 2026-12-13)
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("本周一", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-07T00:00"
        );
        assert_eq!(
            parse_smart_datetime("本周二", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-08T00:00"
        );
        assert_eq!(
            parse_smart_datetime("本周日", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-13T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下周一", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-14T00:00"
        );
        assert_eq!(
            parse_smart_datetime("下周五", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-18T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下周日", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-20T23:59"
        );

        // Anchor: Sunday 2026-12-13 -> 下周一 is tomorrow (Mon 2026-12-14)
        let sunday = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("下周一", sunday, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-14T00:00"
        );
    }

    #[test]
    fn smart_parse_chinese_period_shortcuts() {
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("下周", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T00:00"
        );
        assert_eq!(
            parse_smart_datetime("下个月", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-08T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下月", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2027-01-08T00:00"
        );
        assert_eq!(
            parse_smart_datetime("月底", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-31T23:59"
        );
        assert_eq!(
            parse_smart_datetime("本月月底", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-31T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下月底", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-31T23:59"
        );
        assert_eq!(
            parse_smart_datetime("年底", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-31T23:59"
        );
    }

    #[test]
    fn smart_parse_chinese_relative_date_offsets() {
        let now = sample_now_tue();
        for (expr, expected) in [
            ("+3天", "2026-12-11T00:00"),
            ("3天后", "2026-12-11T00:00"),
            ("+2周", "2026-12-22T00:00"),
            ("2周后", "2026-12-22T00:00"),
            ("+1个月", "2027-01-08T00:00"),
            ("1月后", "2027-01-08T00:00"),
            ("+3 天", "2026-12-11T00:00"),
            ("2 个月后", "2027-02-08T00:00"),
        ] {
            assert_eq!(
                parse_smart_datetime(expr, now, DefaultClockPolicy::DeferStartOfDay)
                    .unwrap()
                    .as_str(),
                expected,
                "failed for '{expr}'"
            );
        }
    }

    #[test]
    fn smart_parse_english_day_shorthands_case_insensitive() {
        let now = sample_now_tue();
        for (expr, expected) in [
            ("tod", "2026-12-08T23:59"),
            ("TODAY", "2026-12-08T23:59"),
            ("tmr", "2026-12-09T23:59"),
            ("Tom", "2026-12-09T23:59"),
            ("tomorrow", "2026-12-09T23:59"),
            ("yd", "2026-12-07T23:59"),
            ("Yesterday", "2026-12-07T23:59"),
        ] {
            assert_eq!(
                parse_smart_datetime(expr, now, DefaultClockPolicy::DueEndOfDay)
                    .unwrap()
                    .as_str(),
                expected,
                "failed for '{expr}'"
            );
        }
    }

    #[test]
    fn smart_parse_english_weekdays_and_next_weekday() {
        // Anchor: Tuesday 2026-12-08
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("wed", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T23:59"
        );
        assert_eq!(
            parse_smart_datetime("FRI", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-11T23:59"
        );
        assert_eq!(
            parse_smart_datetime("mon", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-14T00:00"
        );
        // Same weekday -> strictly upcoming (+7d)
        assert_eq!(
            parse_smart_datetime("tue", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T00:00"
        );
        // `next <weekday>` explicitly resolves to next ISO week
        assert_eq!(
            parse_smart_datetime("next mon", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-14T00:00"
        );
        assert_eq!(
            parse_smart_datetime("NEXT FRI", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-18T23:59"
        );
        assert_eq!(
            parse_smart_datetime("next sun", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-20T23:59"
        );
    }

    #[test]
    fn smart_parse_english_period_shortcuts() {
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("nw", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T00:00"
        );
        assert_eq!(
            parse_smart_datetime("next week", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T00:00"
        );
        assert_eq!(
            parse_smart_datetime("nm", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-08T23:59"
        );
        assert_eq!(
            parse_smart_datetime("next month", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-08T23:59"
        );
        assert_eq!(
            parse_smart_datetime("eow", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-13T23:59"
        );
        assert_eq!(
            parse_smart_datetime("EOM", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-31T23:59"
        );
        assert_eq!(
            parse_smart_datetime("eoy", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-31T23:59"
        );
    }

    #[test]
    fn smart_parse_english_relative_day_week_month_offsets() {
        let now = sample_now_tue();
        for (expr, expected) in [
            ("+3d", "2026-12-11T23:59"),
            ("3d", "2026-12-11T23:59"),
            ("+2w", "2026-12-22T23:59"),
            ("2W", "2026-12-22T23:59"),
            ("+1m", "2027-01-08T23:59"),
            ("1m", "2027-01-08T23:59"),
        ] {
            assert_eq!(
                parse_smart_datetime(expr, now, DefaultClockPolicy::DueEndOfDay)
                    .unwrap()
                    .as_str(),
                expected,
                "failed for '{expr}'"
            );
        }
    }

    #[test]
    fn smart_parse_relative_hour_offsets_preserve_shifted_clock_without_policy_override() {
        let now = sample_now_tue(); // 2026-12-08 10:15:30
        for policy in [
            DefaultClockPolicy::DeferStartOfDay,
            DefaultClockPolicy::DueEndOfDay,
            DefaultClockPolicy::PreserveTime(NaiveTime::from_hms_opt(8, 0, 0).unwrap()),
        ] {
            assert_eq!(
                parse_smart_datetime("+4h", now, policy).unwrap().as_str(),
                "2026-12-08T14:15"
            );
            assert_eq!(
                parse_smart_datetime("4h", now, policy).unwrap().as_str(),
                "2026-12-08T14:15"
            );
            assert_eq!(
                parse_smart_datetime("+3小时", now, policy)
                    .unwrap()
                    .as_str(),
                "2026-12-08T13:15"
            );
            assert_eq!(
                parse_smart_datetime("3小时后", now, policy)
                    .unwrap()
                    .as_str(),
                "2026-12-08T13:15"
            );
        }

        // Crossing midnight into next day
        let late = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(22, 30, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("+4h", late, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T02:30"
        );
    }

    #[test]
    fn smart_parse_optional_trailing_time_24h_and_am_pm_and_fullwidth_colon() {
        let now = sample_now_tue();
        assert_eq!(
            parse_smart_datetime("明天 18:00", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T18:00"
        );
        assert_eq!(
            parse_smart_datetime("明天 18：00", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T18:00"
        );
        assert_eq!(
            parse_smart_datetime("下周五 9:30", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-18T09:30"
        );
        assert_eq!(
            parse_smart_datetime("+3d 14:00", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-11T14:00"
        );
        assert_eq!(
            parse_smart_datetime("tmr 9am", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T09:00"
        );
        assert_eq!(
            parse_smart_datetime("fri 6:30pm", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-11T18:30"
        );
        assert_eq!(
            parse_smart_datetime("next mon 8:15", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-14T08:15"
        );
        assert_eq!(
            parse_smart_datetime("next week 6:30 pm", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-15T18:30"
        );
    }

    #[test]
    fn smart_parse_clamps_short_months_and_handles_leap_years() {
        let jan31_2026 = NaiveDate::from_ymd_opt(2026, 1, 31)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("下个月", jan31_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-02-28T23:59"
        );
        assert_eq!(
            parse_smart_datetime("+1m", jan31_2026, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-02-28T00:00"
        );
        assert_eq!(
            parse_smart_datetime("下月底", jan31_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-02-28T23:59"
        );

        let jan31_2028 = NaiveDate::from_ymd_opt(2028, 1, 31)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("下个月", jan31_2028, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2028-02-29T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下月底", jan31_2028, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2028-02-29T23:59"
        );

        let mar31_2026 = NaiveDate::from_ymd_opt(2026, 3, 31)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("1m", mar31_2026, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-04-30T23:59"
        );
    }

    #[test]
    fn smart_parse_respects_default_clock_policy_variants() {
        let now = sample_now_tue();
        let preserved = NaiveTime::from_hms_opt(14, 30, 0).unwrap();

        assert_eq!(
            parse_smart_datetime("明天", now, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T00:00"
        );
        assert_eq!(
            parse_smart_datetime("明天", now, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2026-12-09T23:59"
        );
        assert_eq!(
            parse_smart_datetime("明天", now, DefaultClockPolicy::PreserveTime(preserved))
                .unwrap()
                .as_str(),
            "2026-12-09T14:30"
        );
        // Explicit time overrides PreserveTime
        assert_eq!(
            parse_smart_datetime(
                "明天 09:00",
                now,
                DefaultClockPolicy::PreserveTime(preserved)
            )
            .unwrap()
            .as_str(),
            "2026-12-09T09:00"
        );
    }

    #[test]
    fn smart_parse_preview_formats_chinese_weekday_and_clock() {
        let now = sample_now_tue();
        let fri = parse_smart_datetime("fri 18:00", now, DefaultClockPolicy::DueEndOfDay).unwrap();
        assert_eq!(
            format_smart_datetime_preview(fri.to_naive(), now),
            "→ 2026-12-11 周五 18:00"
        );

        let wed = parse_smart_datetime("明天 18:00", now, DefaultClockPolicy::DueEndOfDay).unwrap();
        assert_eq!(
            format_smart_datetime_preview(wed.to_naive(), now),
            "→ 2026-12-09 周三 18:00"
        );
    }

    #[test]
    fn smart_parse_rejects_invalid_expressions_times_and_timezones() {
        let now = sample_now_tue();
        for invalid in [
            "",
            "   ",
            "not-a-date",
            "明年今天",
            "2026-02-29",
            "2026-04-31",
            "2026-12/5",
            "13/1",
            "24:00",
            "25:00",
            "12:60",
            "9:5",
            "0am",
            "13pm",
            "明天 25:00",
            "2026-12-03T09:00Z",
            "2026-12-03 09:00+08:00",
            "2026-12-03T09:00-05:00",
            "+d",
            "+天",
            "+4h 18:00",
        ] {
            assert!(
                matches!(
                    parse_smart_datetime(invalid, now, DefaultClockPolicy::DueEndOfDay),
                    Err(CoreError::Validation(_))
                ),
                "expected rejection for '{invalid}'"
            );
        }
    }

    #[test]
    fn smart_parse_enforces_year_bounds_and_overflow_safety() {
        let max_now = NaiveDate::from_ymd_opt(9999, 12, 31)
            .unwrap()
            .and_hms_opt(22, 0, 0)
            .unwrap();
        for expr in ["明天", "+1d", "+1w", "+1m", "+4h", "下月底"] {
            assert!(
                matches!(
                    parse_smart_datetime(expr, max_now, DefaultClockPolicy::DueEndOfDay),
                    Err(CoreError::Validation(_))
                ),
                "expected overflow error for '{expr}' at year 9999"
            );
        }
        let min_now = NaiveDate::from_ymd_opt(0, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        assert!(matches!(
            parse_smart_datetime("昨天", min_now, DefaultClockPolicy::DeferStartOfDay),
            Err(CoreError::Validation(_))
        ));

        let now = sample_now_tue();
        assert!(matches!(
            parse_smart_datetime(
                "+999999999999999999999d",
                now,
                DefaultClockPolicy::DueEndOfDay
            ),
            Err(CoreError::Validation(_))
        ));
    }

    #[test]
    fn smart_parse_handles_year_rollover_correctly() {
        // Thursday, 2026-12-31
        let nye = NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        assert_eq!(
            parse_smart_datetime("明天", nye, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2027-01-01T00:00"
        );
        assert_eq!(
            parse_smart_datetime("eow", nye, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-03T23:59"
        );
        assert_eq!(
            parse_smart_datetime("下周一", nye, DefaultClockPolicy::DeferStartOfDay)
                .unwrap()
                .as_str(),
            "2027-01-04T00:00"
        );
        assert_eq!(
            parse_smart_datetime("下月底", nye, DefaultClockPolicy::DueEndOfDay)
                .unwrap()
                .as_str(),
            "2027-01-31T23:59"
        );
    }
}
