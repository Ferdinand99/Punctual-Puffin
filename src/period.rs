//! Pure time arithmetic: local dates, day limits, ISO weeks, breaks and
//! formatting. Everything is stored in UTC; the organisation's zone is only
//! used here, for display, day limits and weeks. All sums are in seconds;
//! rounding happens only in the `fmt_*` functions.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::civil::{self, ISOWeekDate, Weekday};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};

use crate::org::Org;

/// The zone used when the organisation's zone name is not known.
pub const FALLBACK_ZONE: &str = "Europe/Oslo";

/// The zone for an IANA name, or `None` if the host does not know it. Use
/// this to validate a name when it is saved.
pub fn try_tz_from_name(name: &str) -> Option<TimeZone> {
    TimeZone::get(name).ok()
}

/// Set once the first fallback has been logged, so a bad name does not flood
/// the log when this runs on every request.
static FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);

/// The zone for an IANA name. An unknown name falls back to `Europe/Oslo`
/// (or to UTC if the host does not even know Oslo), so a typo in the settings
/// never stops the app. The first fallback is logged, naming the zone that is
/// really used; later ones are silent.
pub fn tz_from_name(name: &str) -> TimeZone {
    if let Some(tz) = try_tz_from_name(name) {
        return tz;
    }
    let (tz, used) = match try_tz_from_name(FALLBACK_ZONE) {
        Some(oslo) => (oslo, FALLBACK_ZONE),
        None => (TimeZone::UTC, "UTC"),
    };
    if !FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::warn!(zone = name, used, "unknown time zone, using a fallback");
    }
    tz
}

/// Why a local date or time could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodError {
    /// Not a date in the form `YYYY-MM-DD`.
    InvalidDate,
    /// Not a time in the form `HH:MM` (or `HH:MM:SS`).
    InvalidTime,
    /// The moment is outside the range that can be represented.
    OutOfRange,
}

impl fmt::Display for PeriodError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidDate => "invalid date",
            Self::InvalidTime => "invalid time",
            Self::OutOfRange => "date out of range",
        })
    }
}

impl std::error::Error for PeriodError {}

/// The organisation's zone; see [`tz_from_name`].
pub fn tz_of(org: &Org) -> TimeZone {
    tz_from_name(&org.timezone)
}

/// The local calendar date of `t` in `tz`.
pub fn local_date(t: Timestamp, tz: &TimeZone) -> civil::Date {
    t.to_zoned(tz.clone()).date()
}

/// The start of local day `d` as a UTC timestamp. Saturates at the ends of
/// the representable range.
fn start_of_day(d: civil::Date, tz: &TimeZone) -> Timestamp {
    d.to_zoned(tz.clone())
        .map_or(Timestamp::MIN, |z| z.timestamp())
}

/// The limits of local day `d`, half-open `[start, end)`: 23 hours on the
/// day the clock goes forward, 25 on the day it goes back.
pub fn day_bounds(d: civil::Date, tz: &TimeZone) -> (Timestamp, Timestamp) {
    let end = d
        .tomorrow()
        .map_or(Timestamp::MAX, |next| start_of_day(next, tz));
    (start_of_day(d, tz), end)
}

/// The first local midnight strictly after `t`.
pub fn next_midnight(t: Timestamp, tz: &TimeZone) -> Timestamp {
    day_bounds(local_date(t, tz), tz).1
}

/// Reads exactly `YYYY-MM-DD`.
fn parse_date_strict(s: &str) -> Option<civil::Date> {
    let b = s.as_bytes();
    let shape_ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !shape_ok {
        return None;
    }
    civil::Date::new(
        s[0..4].parse().ok()?,
        s[5..7].parse().ok()?,
        s[8..10].parse().ok()?,
    )
    .ok()
}

/// Reads exactly `H:MM` or `HH:MM` (hours 0 to 23, minutes 0 to 59).
fn parse_time_strict(s: &str) -> Option<civil::Time> {
    let (h, m) = s.split_once(':')?;
    let digits = |p: &str| p.bytes().all(|c| c.is_ascii_digit());
    if !(1..=2).contains(&h.len()) || m.len() != 2 || !digits(h) || !digits(m) {
        return None;
    }
    civil::Time::new(h.parse().ok()?, m.parse().ok()?, 0, 0).ok()
}

/// A local date (`"2026-12-11"`) and time (`"08:00"` or `"8:00"`) as a UTC
/// timestamp, whole seconds. The input is strict: a date is exactly
/// `YYYY-MM-DD`, a time exactly `H:MM` or `HH:MM`, with no spaces. A time
/// that does not exist (the hour skipped in spring) moves forward; a time
/// that exists twice (the hour repeated in autumn) takes the earlier one
/// (`Disambiguation::Compatible`).
pub fn parse_local(date: &str, time: &str, tz: &TimeZone) -> Result<Timestamp, PeriodError> {
    let d = parse_date_strict(date).ok_or(PeriodError::InvalidDate)?;
    let t = parse_time_strict(time).ok_or(PeriodError::InvalidTime)?;
    tz.to_ambiguous_timestamp(d.to_datetime(t))
        .compatible()
        .map_err(|_| PeriodError::OutOfRange)
}

/// An ISO 8601 week (Monday to Sunday), written `2026-W50`.
///
/// The fields are private, so a value always names a week that exists; build
/// one with [`IsoWeek::new`], [`IsoWeek::parse`] or [`iso_week`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IsoWeek {
    year: i16,
    week: i8,
    monday: civil::Date,
}

impl IsoWeek {
    /// The week `week` of ISO year `year`; `None` if there is no such week
    /// (for example week 53 in a year that has only 52).
    pub fn new(year: i16, week: i8) -> Option<Self> {
        let monday = ISOWeekDate::new(year, week, Weekday::Monday).ok()?.date();
        Some(Self { year, week, monday })
    }

    /// The ISO year (the year that holds the week's Thursday).
    pub fn year(&self) -> i16 {
        self.year
    }

    /// The week number, 1 to 53.
    pub fn week(&self) -> i8 {
        self.week
    }

    /// Reads `YYYY-Www`; `None` for anything else, including week 53 in a
    /// year that has only 52.
    pub fn parse(s: &str) -> Option<Self> {
        let (y, w) = s.split_once("-W")?;
        if y.len() != 4 || w.len() != 2 || !(y.bytes().chain(w.bytes())).all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Self::new(y.parse().ok()?, w.parse().ok()?)
    }

    /// The Monday of the week.
    pub fn monday(&self) -> civil::Date {
        self.monday
    }

    /// The seven days, Monday first.
    pub fn days(&self) -> [civil::Date; 7] {
        let monday = self.monday();
        std::array::from_fn(|i| {
            monday
                .checked_add(Span::new().days(i as i64))
                .unwrap_or(monday)
        })
    }

    /// The week before.
    pub fn prev(&self) -> Self {
        self.shifted(-7)
    }

    /// The week after.
    pub fn next(&self) -> Self {
        self.shifted(7)
    }

    fn shifted(&self, days: i64) -> Self {
        let monday = self.monday();
        iso_week(monday.checked_add(Span::new().days(days)).unwrap_or(monday))
    }
}

impl fmt::Display for IsoWeek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-W{:02}", self.year, self.week)
    }
}

/// The ISO week that contains `d`.
pub fn iso_week(d: civil::Date) -> IsoWeek {
    let w = d.iso_week_date();
    IsoWeek {
        year: w.year(),
        week: w.week(),
        monday: d
            .checked_sub(Span::new().days(i64::from(d.weekday().to_monday_zero_offset())))
            .unwrap_or(d),
    }
}

/// A break inside an entry: a clock range, or just a number of minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakSpan {
    Range(Timestamp, Timestamp),
    Minutes(i64),
}

/// Why a set of breaks does not fit its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakError {
    /// A break range is not inside the entry.
    Outside,
    /// Two break ranges overlap.
    Overlap,
    /// The breaks together are longer than the entry.
    ExceedsEntry,
    /// The entry or a break has no length (end not after start, or minutes
    /// not above zero).
    Invalid,
}

impl fmt::Display for BreakError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Outside => "a break is outside the entry",
            Self::Overlap => "breaks overlap",
            Self::ExceedsEntry => "breaks are longer than the entry",
            Self::Invalid => "invalid entry or break",
        })
    }
}

impl std::error::Error for BreakError {}

/// The entry's length in seconds minus its breaks. Real elapsed time, so an
/// entry across the clock change counts one hour less (spring) or more
/// (autumn) than the clock shows. Ranges must lie inside the entry and not
/// overlap (touching is fine); the breaks together may be at most as long as
/// the entry.
pub fn net_seconds(
    start: Timestamp,
    end: Timestamp,
    breaks: &[BreakSpan],
) -> Result<i64, BreakError> {
    let total = end.as_second() - start.as_second();
    if total <= 0 {
        return Err(BreakError::Invalid);
    }
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    let mut break_s: i64 = 0;
    for b in breaks {
        match *b {
            BreakSpan::Minutes(m) if m <= 0 => return Err(BreakError::Invalid),
            BreakSpan::Minutes(m) => break_s = break_s.saturating_add(m.saturating_mul(60)),
            BreakSpan::Range(a, b) => {
                let (a, b) = (a.as_second(), b.as_second());
                if b <= a {
                    return Err(BreakError::Invalid);
                }
                if a < start.as_second() || b > end.as_second() {
                    return Err(BreakError::Outside);
                }
                break_s = break_s.saturating_add(b - a);
                ranges.push((a, b));
            }
        }
        // Stop as soon as the running sum passes the entry: the sum can then
        // never overflow, whatever order the breaks come in.
        if break_s > total {
            return Err(BreakError::ExceedsEntry);
        }
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|w| w[1].0 < w[0].1) {
        return Err(BreakError::Overlap);
    }
    Ok(total - break_s)
}

/// The length of one full working day in minutes: a fifth of the week.
pub fn day_target_minutes(weekly_target_min: i64) -> i64 {
    weekly_target_min / 5
}

/// Which public holidays lower the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HolidayCalendar {
    /// The Norwegian public holidays (see [`holidays_no`]).
    #[default]
    Norway,
    /// No public holidays: every Monday to Friday counts.
    None,
}

impl HolidayCalendar {
    /// The stored form: `"no"` or `"none"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Norway => "no",
            Self::None => "none",
        }
    }

    /// The reverse of [`as_str`](Self::as_str).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "no" => Some(Self::Norway),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Easter Sunday of `year` in the Gregorian calendar (the Meeus/Jones/Butcher
/// algorithm).
fn easter_sunday(year: i16) -> Option<civil::Date> {
    let y = i32::from(year);
    let (a, b, c) = (y % 19, y / 100, y % 100);
    let (d, e) = (b / 4, b % 4);
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let (i, k) = (c / 4, c % 4);
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    civil::Date::new(year, i8::try_from(month).ok()?, i8::try_from(day).ok()?).ok()
}

/// The Norwegian public holidays of `year`, in date order: 1 January, Maundy
/// Thursday, Good Friday, Easter Monday, 1 May, 17 May, Ascension Day (39
/// days after Easter), Whit Monday (50 days after Easter), and 25 and 26
/// December. Christmas Eve and New Year's Eve are not public holidays.
pub fn holidays_no(year: i16) -> Vec<civil::Date> {
    let mut days: Vec<civil::Date> = [(1, 1), (5, 1), (5, 17), (12, 25), (12, 26)]
        .into_iter()
        .filter_map(|(m, d)| civil::Date::new(year, m, d).ok())
        .collect();
    if let Some(easter) = easter_sunday(year) {
        for offset in [-3, -2, 1, 39, 50] {
            if let Ok(d) = easter.checked_add(Span::new().days(offset)) {
                days.push(d);
            }
        }
    }
    days.sort_unstable();
    days
}

/// Whether `d` is a public holiday in `cal`.
pub fn is_holiday(cal: HolidayCalendar, d: civil::Date) -> bool {
    match cal {
        HolidayCalendar::Norway => holidays_no(d.year()).contains(&d),
        HolidayCalendar::None => false,
    }
}

/// Whether `d` is a working day: Monday to Friday and not a public holiday
/// in `cal`.
pub fn is_workday(cal: HolidayCalendar, d: civil::Date) -> bool {
    !matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday) && !is_holiday(cal, d)
}

/// A person's weekly target over time. Each step holds from its date (a
/// Monday) until the next step; before the first step, and on a step without
/// minutes, there is no target. A target of 0 is no target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetPlan {
    steps: Vec<(civil::Date, Option<i64>)>,
}

impl TargetPlan {
    /// The plan of `steps` (in any order).
    pub fn new(mut steps: Vec<(civil::Date, Option<i64>)>) -> Self {
        steps.sort_by_key(|(d, _)| *d);
        TargetPlan { steps }
    }

    /// No target, ever.
    pub fn none() -> Self {
        TargetPlan::default()
    }

    /// The same target on every day.
    pub fn fixed(weekly_target_min: Option<i64>) -> Self {
        TargetPlan::new(vec![(civil::Date::MIN, weekly_target_min)])
    }

    /// The weekly target in effect on `d`, in minutes.
    pub fn at(&self, d: civil::Date) -> Option<i64> {
        self.steps
            .iter()
            .rev()
            .find(|(from, _)| *from <= d)
            .and_then(|(_, w)| *w)
            .filter(|w| *w > 0)
    }

    /// The length of a full day on `d` (a fifth of the target in effect).
    pub fn day_minutes(&self, d: civil::Date) -> Option<i64> {
        self.at(d).map(day_target_minutes).filter(|m| *m > 0)
    }

    /// The length of a full day for measuring an absence on `d`: the day in
    /// effect on `d`, or else the first one that comes into effect after it.
    pub fn day_minutes_from(&self, d: civil::Date) -> Option<i64> {
        self.day_minutes(d).or_else(|| {
            self.steps
                .iter()
                .filter(|(from, _)| *from > d)
                .find_map(|(_, w)| w.filter(|w| *w > 0).map(day_target_minutes))
                .filter(|m| *m > 0)
        })
    }

    /// Whether some day of calendar year `year` has a target.
    pub fn has_target_in(&self, year: i16) -> bool {
        civil::Date::new(year, 1, 1).is_ok_and(|jan1| self.at(jan1).is_some())
            || self
                .steps
                .iter()
                .any(|(from, w)| from.year() == year && w.is_some_and(|w| w > 0))
    }

    /// The target for the days `from` to `to` (both included): a fifth of the
    /// target in effect on each working day (Monday to Friday, not a public
    /// holiday in `cal`). `None` when no day in the period has a target.
    pub fn minutes(&self, from: civil::Date, to: civil::Date, cal: HolidayCalendar) -> Option<i64> {
        let mut any = false;
        let mut sum: i64 = 0;
        let mut holidays: (i16, Vec<civil::Date>) = (i16::MIN, Vec::new());
        let mut d = from;
        while d <= to {
            if let Some(w) = self.at(d) {
                any = true;
                let weekday = !matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday);
                let off = match cal {
                    HolidayCalendar::None => false,
                    HolidayCalendar::Norway => {
                        if holidays.0 != d.year() {
                            holidays = (d.year(), holidays_no(d.year()));
                        }
                        holidays.1.contains(&d)
                    }
                };
                if weekday && !off {
                    sum += day_target_minutes(w);
                }
            }
            match d.tomorrow() {
                Ok(next) => d = next,
                Err(_) => break,
            }
        }
        any.then_some(sum)
    }
}

/// The target for the days `from` to `to` (both included): a fifth of the
/// weekly target for every Monday to Friday that is not a public holiday in
/// `cal`. Holidays on a Saturday or Sunday change nothing. Zero when `from`
/// is after `to`.
pub fn target_minutes(
    weekly_target_min: i64,
    from: civil::Date,
    to: civil::Date,
    cal: HolidayCalendar,
) -> i64 {
    let mut workdays: i64 = 0;
    // The holidays of the year being walked, found once per year.
    let mut holidays: (i16, Vec<civil::Date>) = (i16::MIN, Vec::new());
    let mut d = from;
    while d <= to {
        if !matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday) {
            let off = match cal {
                HolidayCalendar::None => false,
                HolidayCalendar::Norway => {
                    if holidays.0 != d.year() {
                        holidays = (d.year(), holidays_no(d.year()));
                    }
                    holidays.1.contains(&d)
                }
            };
            if !off {
                workdays += 1;
            }
        }
        match d.tomorrow() {
            Ok(next) => d = next,
            Err(_) => break,
        }
    }
    workdays * weekly_target_min / 5
}

/// Hours with two decimals, a comma and a real minus sign: `7,50`, `−2,00`.
/// Rounds to the nearest hundredth; a value that rounds to zero has no sign.
pub fn fmt_hours(seconds: i64) -> String {
    let hundredths = (i128::from(seconds).abs() * 100 + 1800) / 3600;
    let sign = if seconds < 0 && hundredths > 0 {
        "\u{2212}"
    } else {
        ""
    };
    format!("{sign}{},{:02}", hundredths / 100, hundredths % 100)
}

/// The local clock time, `08:15`.
pub fn fmt_hm(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned(tz.clone()).strftime("%H:%M").to_string()
}

/// The date the Norwegian way, `07.12.2026`.
pub fn fmt_date_nb(d: civil::Date) -> String {
    format!("{:02}.{:02}.{:04}", d.day(), d.month(), d.year())
}

/// The short Norwegian weekday: `ma`, `ti`, `on`, `to`, `fr`, `lø`, `sø`.
pub fn weekday_short_nb(d: civil::Date) -> &'static str {
    match d.weekday() {
        Weekday::Monday => "ma",
        Weekday::Tuesday => "ti",
        Weekday::Wednesday => "on",
        Weekday::Thursday => "to",
        Weekday::Friday => "fr",
        Weekday::Saturday => "l\u{f8}",
        Weekday::Sunday => "s\u{f8}",
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::civil::date;

    use super::*;

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").unwrap()
    }

    fn at(d: &str, t: &str) -> Timestamp {
        parse_local(d, t, &oslo()).unwrap()
    }

    #[test]
    fn dst_spring_forward_entry_is_one_hour() {
        let s = at("2026-03-29", "01:30");
        let e = at("2026-03-29", "03:30");
        assert_eq!(net_seconds(s, e, &[]).unwrap(), 3600);
    }

    #[test]
    fn dst_fall_back_entry_is_three_hours() {
        // 02:30 exists twice on 2026-10-25; 01:30 and 03:30 are unambiguous.
        let s = at("2026-10-25", "01:30");
        let e = at("2026-10-25", "03:30");
        assert_eq!(net_seconds(s, e, &[]).unwrap(), 10_800);
    }

    #[test]
    fn day_bounds_on_dst_days() {
        let tz = oslo();
        let hours = |d| {
            let (a, b) = day_bounds(d, &tz);
            (b.as_second() - a.as_second()) / 3600
        };
        assert_eq!(hours(date(2026, 3, 29)), 23);
        assert_eq!(hours(date(2026, 10, 25)), 25);
        assert_eq!(hours(date(2026, 10, 26)), 24);
    }

    #[test]
    fn day_bounds_are_half_open_and_contiguous() {
        let tz = oslo();
        let (a, b) = day_bounds(date(2026, 12, 11), &tz);
        assert_eq!(a, "2026-12-10T23:00:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(b, day_bounds(date(2026, 12, 12), &tz).0);
    }

    #[test]
    fn next_midnight_is_local() {
        let t: Timestamp = "2026-12-11T22:30:00Z".parse().unwrap();
        assert_eq!(
            next_midnight(t, &oslo()),
            "2026-12-11T23:00:00Z".parse::<Timestamp>().unwrap()
        );
        // Exactly at local midnight, the next one is a day later.
        let m: Timestamp = "2026-12-11T23:00:00Z".parse().unwrap();
        assert_eq!(
            next_midnight(m, &oslo()),
            "2026-12-12T23:00:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn next_midnight_on_dst_days() {
        // Local 12:00 on the spring day: the next midnight is 22:00Z.
        let t = at("2026-03-29", "12:00");
        assert_eq!(
            next_midnight(t, &oslo()),
            "2026-03-29T22:00:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn next_midnight_on_the_autumn_switch_day() {
        // The day has 25 hours: from local noon the next midnight is 23:00Z.
        let t = at("2026-10-25", "12:00");
        assert_eq!(
            next_midnight(t, &oslo()),
            "2026-10-25T23:00:00Z".parse::<Timestamp>().unwrap()
        );
        // And from the repeated hour itself.
        let t = at("2026-10-25", "02:30");
        assert_eq!(
            next_midnight(t, &oslo()),
            "2026-10-25T23:00:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn local_date_uses_the_zone() {
        let t: Timestamp = "2026-12-11T23:30:00Z".parse().unwrap();
        assert_eq!(local_date(t, &oslo()), date(2026, 12, 12));
        assert_eq!(local_date(t, &TimeZone::UTC), date(2026, 12, 11));
    }

    #[test]
    fn parse_local_handles_gaps_and_folds_compatibly() {
        // 02:30 does not exist on 2026-03-29: Compatible moves it forward.
        assert_eq!(
            parse_local("2026-03-29", "02:30", &oslo()).unwrap(),
            "2026-03-29T01:30:00Z".parse::<Timestamp>().unwrap()
        );
        // 02:30 exists twice on 2026-10-25: Compatible takes the earlier.
        assert_eq!(
            parse_local("2026-10-25", "02:30", &oslo()).unwrap(),
            "2026-10-25T00:30:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_local("2026-12-11", "08:00", &oslo()).unwrap(),
            "2026-12-11T07:00:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn parse_local_rejects_nonsense() {
        let tz = oslo();
        assert_eq!(
            parse_local("2026-02-30", "08:00", &tz),
            Err(PeriodError::InvalidDate)
        );
        assert_eq!(
            parse_local("11.12.2026", "08:00", &tz),
            Err(PeriodError::InvalidDate)
        );
        assert_eq!(
            parse_local("2026-12-11", "25:00", &tz),
            Err(PeriodError::InvalidTime)
        );
        assert_eq!(
            parse_local("2026-12-11", "", &tz),
            Err(PeriodError::InvalidTime)
        );
        for bad in [
            "2026-12-11T08:00",
            "20261211",
            "+002026-12-11",
            "2026-12-11 ",
            " 2026-12-11",
            "2026-1-1",
            "2026-12-1",
            "26-12-11",
            "2026-12-11\u{0}",
        ] {
            assert_eq!(
                parse_local(bad, "08:00", &tz),
                Err(PeriodError::InvalidDate),
                "date {bad:?}"
            );
        }
        for bad in [
            "0800",
            "08",
            "T08:00",
            "08:00:30",
            "08:00:30.5",
            "08:0",
            "08:000",
            ":30",
            "8:",
            "24:00",
            "08:60",
            " 08:00",
            "08:00 ",
            "-1:00",
            "+8:00",
            "008:00",
            "8.00",
        ] {
            assert_eq!(
                parse_local("2026-12-11", bad, &tz),
                Err(PeriodError::InvalidTime),
                "time {bad:?}"
            );
        }
    }

    #[test]
    fn parse_local_accepts_one_digit_hours() {
        let tz = oslo();
        assert_eq!(
            parse_local("2026-12-11", "8:00", &tz).unwrap(),
            parse_local("2026-12-11", "08:00", &tz).unwrap()
        );
        assert_eq!(
            parse_local("2026-12-11", "0:00", &tz).unwrap(),
            "2026-12-10T23:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_local("2026-12-11", "23:59", &tz).unwrap(),
            "2026-12-11T22:59:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn tz_of_reads_the_organisation_zone() {
        let org = Org {
            id: 1,
            name: "Test".into(),
            timezone: "Europe/Berlin".into(),
            admin_sees_all: true,
            max_timer_hours: 12,
            holiday_calendar: HolidayCalendar::Norway,
        };
        assert_eq!(tz_of(&org).iana_name(), Some("Europe/Berlin"));
    }

    #[test]
    fn try_tz_validates_names() {
        assert!(try_tz_from_name("Europe/Oslo").is_some());
        assert!(try_tz_from_name("Mars/Olympus").is_none());
        assert!(try_tz_from_name("").is_none());
    }

    #[test]
    fn unknown_zone_falls_back_to_oslo() {
        let tz = tz_from_name("Mars/Olympus");
        assert_eq!(tz.iana_name(), Some("Europe/Oslo"));
        assert_eq!(
            tz_from_name("Europe/Berlin").iana_name(),
            Some("Europe/Berlin")
        );
    }

    #[test]
    fn iso_week_edges() {
        assert_eq!(iso_week(date(2026, 12, 31)).to_string(), "2026-W53");
        assert_eq!(iso_week(date(2027, 1, 4)).to_string(), "2027-W01");
        assert_eq!(iso_week(date(2027, 1, 3)).to_string(), "2026-W53");
        let w = IsoWeek::parse("2026-W50").unwrap();
        assert_eq!(w, IsoWeek::new(2026, 50).unwrap());
        assert_eq!((w.year(), w.week()), (2026, 50));
        // A week 1 that starts in December, and one that starts in a leap year.
        assert_eq!(iso_week(date(2025, 12, 29)).to_string(), "2026-W01");
        assert_eq!(iso_week(date(2025, 12, 29)).monday(), date(2025, 12, 29));
        assert_eq!(iso_week(date(2024, 12, 30)).to_string(), "2025-W01");
        assert_eq!(iso_week(date(2026, 1, 1)).monday(), date(2025, 12, 29));
        assert_eq!(w.to_string(), "2026-W50");
        assert_eq!(w.monday(), date(2026, 12, 7));
        assert_eq!(w.days()[6], date(2026, 12, 13));
        assert_eq!(w.next().to_string(), "2026-W51");
        assert_eq!(w.prev().to_string(), "2026-W49");
        assert_eq!(
            IsoWeek::parse("2026-W53").unwrap().next().to_string(),
            "2027-W01"
        );
        assert_eq!(
            IsoWeek::parse("2027-W01").unwrap().prev().to_string(),
            "2026-W53"
        );
    }

    #[test]
    fn iso_week_parse_rejects_bad_input() {
        for bad in [
            "2026-W00", "2026-W54", "2027-W53", "2026-50", "2026-W5", "x", "",
        ] {
            assert!(IsoWeek::parse(bad).is_none(), "{bad}");
        }
        assert!(IsoWeek::new(2027, 53).is_none());
        assert!(IsoWeek::new(2026, 0).is_none());
        assert!(IsoWeek::new(2026, 53).is_some());
        assert_eq!(
            IsoWeek::new(2027, 52).unwrap().next().to_string(),
            "2028-W01"
        );
    }

    #[test]
    fn breaks_minutes_and_ranges() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        let b = [
            BreakSpan::Minutes(30),
            BreakSpan::Range(at("2026-12-11", "12:00"), at("2026-12-11", "12:15")),
        ];
        assert_eq!(net_seconds(s, e, &b).unwrap(), 26_100);
    }

    #[test]
    fn break_outside_entry_rejected() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        let b = [BreakSpan::Range(
            at("2026-12-11", "07:00"),
            at("2026-12-11", "07:30"),
        )];
        assert_eq!(net_seconds(s, e, &b), Err(BreakError::Outside));
        let b = [BreakSpan::Range(
            at("2026-12-11", "15:45"),
            at("2026-12-11", "16:15"),
        )];
        assert_eq!(net_seconds(s, e, &b), Err(BreakError::Outside));
    }

    #[test]
    fn break_flush_with_entry_edges_is_inside() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        let b = [BreakSpan::Range(s, at("2026-12-11", "08:30"))];
        assert_eq!(net_seconds(s, e, &b).unwrap(), 27_000);
    }

    #[test]
    fn overlapping_ranges_rejected_touching_allowed() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        let r = |a, b| BreakSpan::Range(at("2026-12-11", a), at("2026-12-11", b));
        assert_eq!(
            net_seconds(s, e, &[r("12:00", "12:30"), r("12:15", "12:45")]),
            Err(BreakError::Overlap)
        );
        // Given out of order, still detected.
        assert_eq!(
            net_seconds(s, e, &[r("12:15", "12:45"), r("12:00", "12:30")]),
            Err(BreakError::Overlap)
        );
        assert_eq!(
            net_seconds(s, e, &[r("12:00", "12:30"), r("12:30", "12:45")]).unwrap(),
            28_800 - 2700
        );
    }

    #[test]
    fn breaks_exceeding_rejected() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        assert_eq!(
            net_seconds(s, e, &[BreakSpan::Minutes(500)]),
            Err(BreakError::ExceedsEntry)
        );
        // Exactly the whole entry is allowed (net 0).
        assert_eq!(net_seconds(s, e, &[BreakSpan::Minutes(480)]).unwrap(), 0);
    }

    #[test]
    fn huge_minutes_break_is_exceeds_not_overflow() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        let range = BreakSpan::Range(at("2026-12-11", "12:00"), at("2026-12-11", "12:15"));
        for huge in [i64::MAX, i64::MAX / 60, i64::MAX / 60 - 1, 1 << 60] {
            let big = BreakSpan::Minutes(huge);
            assert_eq!(
                net_seconds(s, e, &[big, range]),
                Err(BreakError::ExceedsEntry)
            );
            assert_eq!(
                net_seconds(s, e, &[range, big]),
                Err(BreakError::ExceedsEntry)
            );
            assert_eq!(
                net_seconds(s, e, &[big, big]),
                Err(BreakError::ExceedsEntry)
            );
            assert_eq!(net_seconds(s, e, &[big]), Err(BreakError::ExceedsEntry));
        }
    }

    #[test]
    fn invalid_breaks_and_entries_rejected() {
        let s = at("2026-12-11", "08:00");
        let e = at("2026-12-11", "16:00");
        assert_eq!(
            net_seconds(s, e, &[BreakSpan::Minutes(0)]),
            Err(BreakError::Invalid)
        );
        assert_eq!(
            net_seconds(s, e, &[BreakSpan::Minutes(-5)]),
            Err(BreakError::Invalid)
        );
        let r = BreakSpan::Range(at("2026-12-11", "12:30"), at("2026-12-11", "12:00"));
        assert_eq!(net_seconds(s, e, &[r]), Err(BreakError::Invalid));
        assert_eq!(net_seconds(e, s, &[]), Err(BreakError::Invalid));
    }

    #[test]
    fn target_prorated_for_partial_week() {
        // Wednesday to Sunday of 2026-W50: three weekdays.
        assert_eq!(
            target_minutes(
                2250,
                date(2026, 12, 9),
                date(2026, 12, 13),
                HolidayCalendar::None
            ),
            1350
        );
    }

    #[test]
    fn target_for_full_and_multi_week_and_empty_ranges() {
        assert_eq!(
            target_minutes(
                2250,
                date(2026, 12, 7),
                date(2026, 12, 13),
                HolidayCalendar::None
            ),
            2250
        );
        assert_eq!(
            target_minutes(
                2250,
                date(2026, 12, 7),
                date(2026, 12, 20),
                HolidayCalendar::None
            ),
            4500
        );
        // Weekend only, and from after to.
        assert_eq!(
            target_minutes(
                2250,
                date(2026, 12, 12),
                date(2026, 12, 13),
                HolidayCalendar::None
            ),
            0
        );
        assert_eq!(
            target_minutes(
                2250,
                date(2026, 12, 13),
                date(2026, 12, 7),
                HolidayCalendar::None
            ),
            0
        );
        assert_eq!(
            target_minutes(
                0,
                date(2026, 12, 7),
                date(2026, 12, 13),
                HolidayCalendar::None
            ),
            0
        );
    }

    #[test]
    fn easter_dates_for_known_years() {
        for (y, m, d) in [
            (2000, 4, 23),
            (2011, 4, 24),
            (2019, 4, 21),
            (2024, 3, 31),
            (2025, 4, 20),
            (2026, 4, 5),
            (2027, 3, 28),
            (2038, 4, 25),
        ] {
            assert_eq!(easter_sunday(y), Some(date(y, m, d)), "{y}");
        }
    }

    #[test]
    fn norwegian_holidays_of_2026() {
        assert_eq!(
            holidays_no(2026),
            [
                date(2026, 1, 1),
                date(2026, 4, 2),
                date(2026, 4, 3),
                date(2026, 4, 6),
                date(2026, 5, 1),
                date(2026, 5, 14),
                date(2026, 5, 17),
                date(2026, 5, 25),
                date(2026, 12, 25),
                date(2026, 12, 26),
            ]
        );
        // Not holidays: the eves.
        assert!(!is_holiday(HolidayCalendar::Norway, date(2026, 12, 24)));
        assert!(!is_holiday(HolidayCalendar::Norway, date(2026, 12, 31)));
        assert!(is_holiday(HolidayCalendar::Norway, date(2026, 5, 17)));
        assert!(!is_holiday(HolidayCalendar::None, date(2026, 5, 17)));
    }

    #[test]
    fn holiday_calendar_round_trips_and_defaults_to_norway() {
        assert_eq!(HolidayCalendar::default(), HolidayCalendar::Norway);
        for c in [HolidayCalendar::Norway, HolidayCalendar::None] {
            assert_eq!(HolidayCalendar::parse(c.as_str()), Some(c));
        }
        assert_eq!(HolidayCalendar::parse("se"), None);
        assert_eq!(HolidayCalendar::Norway.as_str(), "no");
    }

    #[test]
    fn easter_week_target_loses_the_holidays() {
        let no = HolidayCalendar::Norway;
        // 2026-W14 (30 March to 5 April): Maundy Thursday and Good Friday.
        let w14 = IsoWeek::parse("2026-W14").unwrap();
        assert_eq!(target_minutes(2250, w14.monday(), w14.days()[6], no), 1350);
        // 2026-W15 starts with Easter Monday.
        let w15 = w14.next();
        assert_eq!(target_minutes(2250, w15.monday(), w15.days()[6], no), 1800);
        // Across both weeks: 10 weekdays minus 3 holidays.
        assert_eq!(target_minutes(2250, w14.monday(), w15.days()[6], no), 3150);
        // Without the calendar nothing changes.
        let none = HolidayCalendar::None;
        assert_eq!(
            target_minutes(2250, w14.monday(), w14.days()[6], none),
            2250
        );
    }

    #[test]
    fn holiday_on_a_weekend_removes_nothing() {
        let no = HolidayCalendar::Norway;
        // 17 May 2026 is a Sunday; 26 December 2026 is a Saturday.
        let w20 = IsoWeek::parse("2026-W20").unwrap();
        assert!(w20.days().contains(&date(2026, 5, 17)));
        // Only Ascension Day (Thursday 14 May) lowers that week, not Sunday 17 May.
        assert_eq!(target_minutes(2250, w20.monday(), w20.days()[6], no), 1800);
        assert_eq!(
            target_minutes(2250, w20.monday(), w20.days()[6], no),
            target_minutes(2250, w20.monday(), date(2026, 5, 16), no)
        );
        assert_eq!(
            target_minutes(2250, date(2026, 12, 26), date(2026, 12, 26), no),
            0
        );
    }

    #[test]
    fn holiday_on_a_weekday_in_a_year_change_week() {
        let no = HolidayCalendar::Norway;
        // 2026-W53 (28 December to 3 January) holds Friday 1 January 2027.
        let w = IsoWeek::parse("2026-W53").unwrap();
        assert_eq!(target_minutes(2250, w.monday(), w.days()[6], no), 1800);
        // 2026-W52: Friday 25 December; Saturday 26 December changes nothing.
        let w = IsoWeek::parse("2026-W52").unwrap();
        assert_eq!(target_minutes(2250, w.monday(), w.days()[6], no), 1800);
        // A range over the year change finds the holidays of both years.
        assert_eq!(
            target_minutes(2250, date(2026, 12, 21), date(2027, 1, 3), no),
            2250 * 2 - 900
        );
    }

    #[test]
    fn day_target_is_a_fifth_of_the_week() {
        assert_eq!(day_target_minutes(2250), 450);
    }

    #[test]
    fn fmt_hours_norwegian() {
        assert_eq!(fmt_hours(27_000), "7,50");
        assert_eq!(fmt_hours(-7200), "\u{2212}2,00");
        assert_eq!(fmt_hours(0), "0,00");
        assert_eq!(fmt_hours(49 * 3600), "49,00");
        // Rounds to the nearest hundredth, and never prints a minus zero.
        assert_eq!(fmt_hours(3600 + 20), "1,01");
        assert_eq!(fmt_hours(-10), "0,00");
        assert_eq!(fmt_hours(-3600 - 20), "\u{2212}1,01");
    }

    #[test]
    fn fmt_hm_and_dates() {
        let tz = oslo();
        let t: Timestamp = "2026-12-11T07:15:00Z".parse().unwrap();
        assert_eq!(fmt_hm(t, &tz), "08:15");
        let t: Timestamp = "2026-07-01T07:15:00Z".parse().unwrap();
        assert_eq!(fmt_hm(t, &tz), "09:15");
        assert_eq!(fmt_date_nb(date(2026, 12, 7)), "07.12.2026");
        let names: Vec<_> = IsoWeek::parse("2026-W50")
            .unwrap()
            .days()
            .iter()
            .map(|d| weekday_short_nb(*d))
            .collect();
        assert_eq!(names, ["ma", "ti", "on", "to", "fr", "l\u{f8}", "s\u{f8}"]);
    }

    #[test]
    fn target_plans_change_by_the_week() {
        let plan = TargetPlan::new(vec![
            (date(2026, 6, 1), Some(1800)),
            (date(2026, 1, 5), Some(2250)),
            (date(2026, 9, 7), None),
        ]);
        assert_eq!(plan.at(date(2026, 1, 4)), None);
        assert_eq!(plan.at(date(2026, 1, 5)), Some(2250));
        assert_eq!(plan.at(date(2026, 5, 31)), Some(2250));
        assert_eq!(plan.at(date(2026, 6, 1)), Some(1800));
        assert_eq!(plan.at(date(2026, 9, 7)), None);
        assert_eq!(plan.day_minutes(date(2026, 3, 2)), Some(450));
        assert_eq!(plan.day_minutes_from(date(2025, 12, 1)), Some(450));
        assert_eq!(plan.day_minutes_from(date(2026, 10, 1)), None);
        let cal = HolidayCalendar::None;
        // A week before and after the change, and a week with none.
        assert_eq!(
            plan.minutes(date(2026, 5, 25), date(2026, 5, 31), cal),
            Some(2250)
        );
        assert_eq!(
            plan.minutes(date(2026, 6, 1), date(2026, 6, 7), cal),
            Some(1800)
        );
        assert_eq!(plan.minutes(date(2026, 9, 7), date(2026, 9, 13), cal), None);
        // Two days at each side of a change: 2 x 450 + 3 x 360.
        assert_eq!(
            plan.minutes(date(2026, 5, 28), date(2026, 6, 3), cal),
            Some(900 + 1080)
        );
        // A target of 0 is no target.
        assert_eq!(TargetPlan::fixed(Some(0)).at(date(2026, 1, 1)), None);
        assert_eq!(
            TargetPlan::none().minutes(date(2026, 1, 1), date(2026, 12, 31), cal),
            None
        );
        assert!(plan.has_target_in(2026));
        assert!(!plan.has_target_in(2025));
        assert!(!TargetPlan::none().has_target_in(2026));
        // The fixed plan matches target_minutes.
        let fixed = TargetPlan::fixed(Some(2250));
        let no = HolidayCalendar::Norway;
        assert_eq!(
            fixed.minutes(date(2026, 3, 30), date(2026, 4, 5), no),
            Some(target_minutes(
                2250,
                date(2026, 3, 30),
                date(2026, 4, 5),
                no
            ))
        );
    }

    #[test]
    fn workdays_skip_weekends_and_public_holidays() {
        let no = HolidayCalendar::Norway;
        assert!(is_workday(no, date(2026, 12, 7)));
        assert!(!is_workday(no, date(2026, 12, 12)));
        assert!(!is_workday(no, date(2026, 12, 25)));
        assert!(is_workday(HolidayCalendar::None, date(2026, 12, 25)));
    }
}
