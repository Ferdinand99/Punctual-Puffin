//! Pure time arithmetic: local dates, day limits, ISO weeks, breaks and
//! formatting. Everything is stored in UTC; the organisation's zone is only
//! used here, for display, day limits and weeks. All sums are in seconds;
//! rounding happens only in the `fmt_*` functions.

use std::fmt;

use jiff::civil::{self, ISOWeekDate, Weekday};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};

use crate::org::Org;

/// The zone used when the organisation's zone name is not known.
pub const FALLBACK_ZONE: &str = "Europe/Oslo";

/// The zone for an IANA name. An unknown name falls back to `Europe/Oslo`
/// and logs a warning, so a typo in the settings never stops the app.
pub fn tz_from_name(name: &str) -> TimeZone {
    match TimeZone::get(name) {
        Ok(tz) => tz,
        Err(e) => {
            tracing::warn!(zone = name, error = %e, "unknown time zone, using {FALLBACK_ZONE}");
            TimeZone::get(FALLBACK_ZONE).unwrap_or(TimeZone::UTC)
        }
    }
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

/// A local date and time (`"2026-12-11"`, `"08:00"`) as a UTC timestamp. A
/// time that does not exist (the hour skipped in spring) moves forward; a time
/// that exists twice (the hour repeated in autumn) takes the earlier one
/// (`Disambiguation::Compatible`).
pub fn parse_local(date: &str, time: &str, tz: &TimeZone) -> Result<Timestamp, PeriodError> {
    let d: civil::Date = date.trim().parse().map_err(|_| PeriodError::InvalidDate)?;
    let t: civil::Time = time.trim().parse().map_err(|_| PeriodError::InvalidTime)?;
    tz.to_ambiguous_timestamp(d.to_datetime(t))
        .compatible()
        .map_err(|_| PeriodError::OutOfRange)
}

/// An ISO 8601 week (Monday to Sunday), written `2026-W50`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IsoWeek {
    pub year: i16,
    pub week: i8,
}

impl IsoWeek {
    /// Reads `YYYY-Www`; `None` for anything else, including week 53 in a
    /// year that has only 52.
    pub fn parse(s: &str) -> Option<Self> {
        let (y, w) = s.split_once("-W")?;
        if y.len() != 4 || w.len() != 2 || !(y.bytes().chain(w.bytes())).all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let (year, week) = (y.parse().ok()?, w.parse().ok()?);
        // Building the date is what checks that the week exists.
        ISOWeekDate::new(year, week, Weekday::Monday).ok()?;
        Some(Self { year, week })
    }

    /// The Monday of the week.
    pub fn monday(&self) -> civil::Date {
        ISOWeekDate::new(self.year, self.week, Weekday::Monday)
            .map_or(civil::Date::MIN, |w| w.date())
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
                break_s += b - a;
                ranges.push((a, b));
            }
        }
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|w| w[1].0 < w[0].1) {
        return Err(BreakError::Overlap);
    }
    if break_s > total {
        return Err(BreakError::ExceedsEntry);
    }
    Ok(total - break_s)
}

/// The length of one full working day in minutes: a fifth of the week.
pub fn day_target_minutes(weekly_target_min: i64) -> i64 {
    weekly_target_min / 5
}

/// The target for the days `from` to `to` (both included): a fifth of the
/// weekly target for every Monday to Friday. Zero when `from` is after `to`.
pub fn target_minutes(weekly_target_min: i64, from: civil::Date, to: civil::Date) -> i64 {
    let mut weekdays: i64 = 0;
    let mut d = from;
    while d <= to {
        if !matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday) {
            weekdays += 1;
        }
        match d.tomorrow() {
            Ok(next) => d = next,
            Err(_) => break,
        }
    }
    weekdays * weekly_target_min / 5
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
    }

    #[test]
    fn tz_of_reads_the_organisation_zone() {
        let org = Org {
            id: 1,
            name: "Test".into(),
            timezone: "Europe/Berlin".into(),
            admin_sees_all: true,
            max_timer_hours: 12,
        };
        assert_eq!(tz_of(&org).iana_name(), Some("Europe/Berlin"));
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
        assert_eq!(
            w,
            IsoWeek {
                year: 2026,
                week: 50
            }
        );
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
            target_minutes(2250, date(2026, 12, 9), date(2026, 12, 13)),
            1350
        );
    }

    #[test]
    fn target_for_full_and_multi_week_and_empty_ranges() {
        assert_eq!(
            target_minutes(2250, date(2026, 12, 7), date(2026, 12, 13)),
            2250
        );
        assert_eq!(
            target_minutes(2250, date(2026, 12, 7), date(2026, 12, 20)),
            4500
        );
        // Weekend only, and from after to.
        assert_eq!(
            target_minutes(2250, date(2026, 12, 12), date(2026, 12, 13)),
            0
        );
        assert_eq!(
            target_minutes(2250, date(2026, 12, 13), date(2026, 12, 7)),
            0
        );
        assert_eq!(target_minutes(0, date(2026, 12, 7), date(2026, 12, 13)), 0);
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
}
