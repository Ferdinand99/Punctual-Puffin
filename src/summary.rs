//! Weekly and period totals: counted work, other work, holiday, sickness,
//! target and deviation, and the vacation balance for a calendar year. Pure
//! logic over lines the callers have loaded; all sums are in seconds, and
//! rounding happens only when formatting.

use jiff::civil;

use crate::period::{self, HolidayCalendar};

/// What kind of absence a day is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsenceKind {
    Holiday,
    Sickness,
}

impl AbsenceKind {
    /// The value stored in the `absences.kind` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Holiday => "holiday",
            Self::Sickness => "sickness",
        }
    }

    /// The reverse of [`as_str`](Self::as_str).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "holiday" => Some(Self::Holiday),
            "sickness" => Some(Self::Sickness),
            _ => None,
        }
    }
}

/// Net work on one local day for one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkLine {
    pub date: civil::Date,
    pub project_id: Option<i64>,
    /// Whether the project counts toward the weekly target.
    pub counts: bool,
    pub seconds: i64,
}

/// One absence row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsenceLine {
    pub date: civil::Date,
    pub kind: AbsenceKind,
    pub minutes: i64,
}

/// The sums for a period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// Work on projects that count toward the target.
    pub counted_s: i64,
    /// Other work: no project, or a project that does not count.
    pub other_s: i64,
    pub holiday_s: i64,
    pub sickness_s: i64,
    /// `None` when the person has no weekly target.
    pub target_s: Option<i64>,
    /// Counted work plus holiday plus sickness, minus the target.
    pub deviation_s: Option<i64>,
}

impl Totals {
    /// What is measured against the target: counted work, holiday and sickness.
    pub fn sum_s(&self) -> i64 {
        self.counted_s + self.holiday_s + self.sickness_s
    }
}

/// The totals for the days `from` to `to` (both included); lines on other
/// days are ignored. The target is a fifth of the weekly target for every
/// Monday to Friday in the period that is not a public holiday in `cal`, so a
/// partial week gets a partial target. Work logged on a holiday still counts.
pub fn totals(
    work: &[WorkLine],
    absences: &[AbsenceLine],
    weekly_target_min: Option<i64>,
    from: civil::Date,
    to: civil::Date,
    cal: HolidayCalendar,
) -> Totals {
    let inside = |d: civil::Date| d >= from && d <= to;
    let (mut counted_s, mut other_s) = (0, 0);
    for w in work.iter().filter(|w| inside(w.date)) {
        if w.counts && w.project_id.is_some() {
            counted_s += w.seconds;
        } else {
            other_s += w.seconds;
        }
    }
    let (mut holiday_s, mut sickness_s) = (0, 0);
    for a in absences.iter().filter(|a| inside(a.date)) {
        match a.kind {
            AbsenceKind::Holiday => holiday_s += a.minutes * 60,
            AbsenceKind::Sickness => sickness_s += a.minutes * 60,
        }
    }
    let target_s = weekly_target_min.map(|w| period::target_minutes(w, from, to, cal) * 60);
    let mut t = Totals {
        counted_s,
        other_s,
        holiday_s,
        sickness_s,
        target_s,
        deviation_s: None,
    };
    t.deviation_s = target_s.map(|target| t.sum_s() - target);
    t
}

/// How much of the year's vacation is used. Days are counted as minutes
/// divided by the length of a full day, so half a day counts as 0,5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacationBalance {
    /// The person's vacation days for the year.
    pub total_days: i64,
    /// Holiday minutes in the year.
    pub used_min: i64,
    /// Minutes in a full day (weekly target / 5); always above zero.
    pub day_min: i64,
}

impl VacationBalance {
    /// Days used.
    pub fn used_days(&self) -> f64 {
        self.used_min as f64 / self.day_min as f64
    }

    /// Days left; negative when more is taken than the year allows.
    pub fn left_days(&self) -> f64 {
        self.total_days as f64 - self.used_days()
    }
}

/// The vacation balance for calendar year `year`: only holiday absences dated
/// in that year count, never sickness. `None` when the person has no weekly
/// target (or one too small to give a day any length): then a day cannot be
/// measured, and the caller shows that a target is needed instead of a
/// balance that looks full.
pub fn vacation_balance(
    total_days: i64,
    weekly_target_min: Option<i64>,
    year: i16,
    absences: &[AbsenceLine],
) -> Option<VacationBalance> {
    let day_min = period::day_target_minutes(weekly_target_min?);
    if day_min <= 0 {
        return None;
    }
    let used_min = absences
        .iter()
        .filter(|a| a.kind == AbsenceKind::Holiday && a.date.year() == year)
        .map(|a| a.minutes)
        .sum();
    Some(VacationBalance {
        total_days,
        used_min,
        day_min,
    })
}

/// Days the Norwegian way: comma, at most two decimals, no trailing zeros
/// (`3,5`, `25`, `0,25`) and a real minus sign.
pub fn fmt_days(days: f64) -> String {
    let hundredths = (days.abs() * 100.0).round() as i64;
    let sign = if days < 0.0 && hundredths > 0 {
        "\u{2212}"
    } else {
        ""
    };
    let (whole, frac) = (hundredths / 100, hundredths % 100);
    match frac {
        0 => format!("{sign}{whole}"),
        f if f % 10 == 0 => format!("{sign}{whole},{}", f / 10),
        f => format!("{sign}{whole},{f:02}"),
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;
    use crate::period::{self, BreakSpan, IsoWeek};

    const H: i64 = 3600;

    fn work(d: (i16, i8, i8), project: Option<i64>, counts: bool, seconds: i64) -> WorkLine {
        WorkLine {
            date: date(d.0, d.1, d.2),
            project_id: project,
            counts,
            seconds,
        }
    }

    const WEEK_FROM: (i16, i8, i8) = (2026, 12, 7);

    fn week() -> (jiff::civil::Date, jiff::civil::Date) {
        (date(2026, 12, 7), date(2026, 12, 13))
    }

    #[test]
    fn totals_split_and_deviation() {
        let (from, to) = week();
        let w = [
            work(WEEK_FROM, Some(1), true, 30 * H),
            work(WEEK_FROM, Some(2), false, 2 * H),
        ];
        let a = [AbsenceLine {
            date: date(2026, 12, 11),
            kind: AbsenceKind::Holiday,
            minutes: 450,
        }];
        let t = totals(&w, &a, Some(2250), from, to, HolidayCalendar::None);
        assert_eq!(t.counted_s, 30 * H);
        assert_eq!(t.other_s, 2 * H);
        assert_eq!(t.holiday_s, 7 * H + 1800);
        assert_eq!(t.sickness_s, 0);
        assert_eq!(t.sum_s(), 37 * H + 1800);
        assert_eq!(t.target_s, Some(37 * H + 1800));
        assert_eq!(t.deviation_s, Some(0));
    }

    #[test]
    fn public_holidays_lower_the_target_and_work_on_them_counts() {
        // 2026-W14: Maundy Thursday and Good Friday; 7,5 h worked on each of
        // the three other days.
        let from = date(2026, 3, 30);
        let to = date(2026, 4, 5);
        let w: Vec<_> = [(3, 30), (3, 31), (4, 1)]
            .iter()
            .map(|&(m, d)| work((2026, m, d), Some(1), true, 7 * H + 1800))
            .collect();
        let t = totals(&w, &[], Some(2250), from, to, HolidayCalendar::Norway);
        assert_eq!(t.target_s, Some(22 * H + 1800));
        assert_eq!(t.deviation_s, Some(0));
        // Working on Good Friday as well gives a plus.
        let mut more = w.clone();
        more.push(work((2026, 4, 3), Some(1), true, 2 * H));
        let t = totals(&more, &[], Some(2250), from, to, HolidayCalendar::Norway);
        assert_eq!(t.deviation_s, Some(2 * H));
        // Without the calendar the same week is 15 hours short.
        let t = totals(&w, &[], Some(2250), from, to, HolidayCalendar::None);
        assert_eq!(t.deviation_s, Some(-15 * H));
    }

    #[test]
    fn work_without_project_is_other() {
        let (from, to) = week();
        let w = [work(WEEK_FROM, None, true, 3 * H)];
        let t = totals(&w, &[], Some(2250), from, to, HolidayCalendar::None);
        assert_eq!((t.counted_s, t.other_s), (0, 3 * H));
        assert_eq!(t.deviation_s, Some(-(37 * H + 1800)));
    }

    #[test]
    fn sickness_counts_and_is_separate() {
        let (from, to) = week();
        let a = [
            AbsenceLine {
                date: date(2026, 12, 8),
                kind: AbsenceKind::Sickness,
                minutes: 450,
            },
            AbsenceLine {
                date: date(2026, 12, 9),
                kind: AbsenceKind::Sickness,
                minutes: 60,
            },
        ];
        let t = totals(&[], &a, Some(2250), from, to, HolidayCalendar::None);
        assert_eq!((t.sickness_s, t.holiday_s), (8 * H + 1800, 0));
        assert_eq!(t.sum_s(), 8 * H + 1800);
    }

    #[test]
    fn home_work_counts_toward_target() {
        let (from, to) = week();
        let w: Vec<_> = (7..=11)
            .map(|d| work((2026, 12, d), Some(7), true, 7 * H + 1800))
            .collect();
        let t = totals(&w, &[], Some(2250), from, to, HolidayCalendar::None);
        assert_eq!(t.counted_s, 37 * H + 1800);
        assert_eq!(t.deviation_s, Some(0));
    }

    #[test]
    fn no_target_means_no_deviation() {
        let (from, to) = week();
        let w = [work(WEEK_FROM, Some(1), true, H)];
        let t = totals(&w, &[], None, from, to, HolidayCalendar::None);
        assert_eq!((t.target_s, t.deviation_s), (None, None));
        assert_eq!(t.counted_s, H);
    }

    #[test]
    fn partial_period_prorates_target_and_ignores_lines_outside() {
        // Wednesday to Friday: 3 x 7,5 h.
        let from = date(2026, 12, 9);
        let to = date(2026, 12, 11);
        let w = [
            work((2026, 12, 8), Some(1), true, 9 * H), // before the range
            work((2026, 12, 9), Some(1), true, 8 * H),
        ];
        let t = totals(&w, &[], Some(2250), from, to, HolidayCalendar::None);
        assert_eq!(t.counted_s, 8 * H);
        assert_eq!(t.target_s, Some(22 * H + 1800));
        assert_eq!(t.deviation_s, Some(8 * H - (22 * H + 1800)));
    }

    #[test]
    fn week_with_dst_sums_correctly() {
        // 2026-W13 contains the spring change (Sunday 29 March). Each day is
        // seven real hours; on the Sunday the clock shows eight.
        let tz = period::tz_from_name("Europe/Oslo");
        let w13 = IsoWeek::parse("2026-W13").unwrap();
        let mut lines = Vec::new();
        for (i, d) in w13.days().iter().enumerate() {
            let day = d.to_string();
            let (start, end) = if i == 6 {
                ("00:30", "08:30")
            } else {
                ("08:00", "15:00")
            };
            let s = period::parse_local(&day, start, &tz).unwrap();
            let e = period::parse_local(&day, end, &tz).unwrap();
            let net = period::net_seconds(s, e, &[]).unwrap();
            lines.push(WorkLine {
                date: period::local_date(s, &tz),
                project_id: Some(1),
                counts: true,
                seconds: net,
            });
        }
        assert_eq!(lines[6].seconds, 7 * H);
        let t = totals(
            &lines,
            &[],
            None,
            w13.monday(),
            w13.days()[6],
            HolidayCalendar::None,
        );
        assert_eq!(t.counted_s, 49 * H);
    }

    #[test]
    fn dst_entry_with_break_nets_real_time() {
        let tz = period::tz_from_name("Europe/Oslo");
        let s = period::parse_local("2026-03-29", "01:00", &tz).unwrap();
        let e = period::parse_local("2026-03-29", "05:00", &tz).unwrap();
        // Four clock hours, three real hours, 30 minutes break.
        assert_eq!(
            period::net_seconds(s, e, &[BreakSpan::Minutes(30)]).unwrap(),
            2 * H + 1800
        );
    }

    #[test]
    fn absence_kind_round_trips() {
        for k in [AbsenceKind::Holiday, AbsenceKind::Sickness] {
            assert_eq!(AbsenceKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(AbsenceKind::parse("leave"), None);
    }

    #[test]
    fn vacation_balance_counts_full_and_partial_days() {
        // 25 days, 3 full days (450 min each) plus 3,75 h = 225 min.
        let mk = |d, minutes| AbsenceLine {
            date: date(2026, 6, d),
            kind: AbsenceKind::Holiday,
            minutes,
        };
        let lines = [mk(1, 450), mk(2, 450), mk(3, 450), mk(4, 225)];
        let b = vacation_balance(25, Some(2250), 2026, &lines).unwrap();
        assert_eq!(b.used_days(), 3.5);
        assert_eq!(b.left_days(), 21.5);
        assert_eq!(b.total_days, 25);
    }

    #[test]
    fn vacation_balance_is_per_calendar_year_and_holiday_only() {
        let lines = [
            AbsenceLine {
                date: date(2025, 12, 31),
                kind: AbsenceKind::Holiday,
                minutes: 450,
            },
            AbsenceLine {
                date: date(2026, 1, 1),
                kind: AbsenceKind::Holiday,
                minutes: 450,
            },
            AbsenceLine {
                date: date(2026, 12, 31),
                kind: AbsenceKind::Holiday,
                minutes: 450,
            },
            AbsenceLine {
                date: date(2027, 1, 1),
                kind: AbsenceKind::Holiday,
                minutes: 450,
            },
            AbsenceLine {
                date: date(2026, 3, 2),
                kind: AbsenceKind::Sickness,
                minutes: 450,
            },
        ];
        let b = vacation_balance(25, Some(2250), 2026, &lines).unwrap();
        assert_eq!(b.used_days(), 2.0);
        assert_eq!(b.left_days(), 23.0);
    }

    #[test]
    fn vacation_balance_can_go_negative_and_needs_a_target() {
        let lines = [AbsenceLine {
            date: date(2026, 6, 1),
            kind: AbsenceKind::Holiday,
            minutes: 450,
        }];
        assert_eq!(
            vacation_balance(0, Some(2250), 2026, &lines)
                .unwrap()
                .left_days(),
            -1.0
        );
        // Without a weekly target a day has no length: no balance, not a full one.
        assert_eq!(vacation_balance(25, None, 2026, &lines), None);
        assert_eq!(vacation_balance(25, Some(0), 2026, &lines), None);
        assert_eq!(vacation_balance(25, Some(4), 2026, &lines), None);
    }

    #[test]
    fn fmt_days_norwegian() {
        assert_eq!(fmt_days(3.5), "3,5");
        assert_eq!(fmt_days(21.5), "21,5");
        assert_eq!(fmt_days(25.0), "25");
        assert_eq!(fmt_days(0.25), "0,25");
        assert_eq!(fmt_days(-1.0), "\u{2212}1");
    }
}
