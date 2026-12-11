//! Weekly and period totals: counted work, other work, holiday, sickness,
//! target and deviation, and the vacation balance for a calendar year. The
//! sums are pure logic over lines the callers have loaded ([`totals`],
//! [`vacation_balance`]); [`load_range`] loads them from the database. All
//! sums are in seconds, and rounding happens only when formatting.

use jiff::civil;
use rusqlite::Connection;

use crate::org::{self, Org};
use crate::period::{self, HolidayCalendar, TargetPlan};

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
    /// A full day: one day of the vacation balance, whatever its minutes.
    pub full_day: bool,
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
/// days are ignored. The target is a fifth of the weekly target in effect on
/// each Monday to Friday in the period that is not a public holiday in
/// `cal`, so a partial week gets a partial target and a week in which the
/// target changes is exact per day. Work logged on a holiday still counts.
pub fn totals(
    work: &[WorkLine],
    absences: &[AbsenceLine],
    target: &TargetPlan,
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
    let target_s = target.minutes(from, to, cal).map(|m| m * 60);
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

/// How much of the year's vacation is used. A full day counts as one day,
/// whatever the weekly target was when it was saved (so changing the target
/// later does not move the balance); a part of a day counts as its minutes
/// divided by the length of a full day on that day, so half a day counts as
/// 0,5.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VacationBalance {
    /// The person's vacation days for the year.
    pub total_days: i64,
    /// Full days of holiday in the year.
    pub full_days: i64,
    /// The parts of days, in days.
    pub partial_days: f64,
}

impl VacationBalance {
    /// Days used.
    pub fn used_days(&self) -> f64 {
        self.full_days as f64 + self.partial_days
    }

    /// Days left; negative when more is taken than the year allows.
    pub fn left_days(&self) -> f64 {
        self.total_days as f64 - self.used_days()
    }
}

/// The vacation balance for calendar year `year` with `total_days` (that
/// year's days): only holiday absences dated in that year count, never
/// sickness. A part of a day is measured by the day in effect on its date
/// (or, if there was no target yet, the first one after it). `None` when no
/// day of the year has a weekly target, or a part of a day cannot be
/// measured: the caller then shows that a target is needed instead of a
/// balance that looks full.
pub fn vacation_balance(
    total_days: i64,
    target: &TargetPlan,
    year: i16,
    absences: &[AbsenceLine],
) -> Option<VacationBalance> {
    if !target.has_target_in(year) {
        return None;
    }
    let (mut full_days, mut partial_days) = (0, 0.0);
    for a in absences
        .iter()
        .filter(|a| a.kind == AbsenceKind::Holiday && a.date.year() == year)
    {
        if a.full_day {
            full_days += 1;
        } else {
            let day = target.day_minutes_from(a.date)?;
            partial_days += a.minutes as f64 / day as f64;
        }
    }
    Some(VacationBalance {
        total_days,
        full_days,
        partial_days,
    })
}

/// The person's absences on the days `from` to `to` as lines for [`totals`]
/// and [`vacation_balance`].
pub fn absence_lines(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    from: civil::Date,
    to: civil::Date,
) -> rusqlite::Result<Vec<AbsenceLine>> {
    Ok(
        crate::absences::list_range(conn, org_id, user_id, from, to)?
            .iter()
            .map(crate::absences::Absence::line)
            .collect(),
    )
}

/// The totals of `user_id` for the days `from` to `to` (both included), as
/// they are stored: finished entries only (a running entry has no time yet),
/// each on the local day it starts, counted when its project counts toward
/// the target; the absences on those days; the person's weekly target and
/// the organisation's public holidays.
pub fn load_range(
    conn: &Connection,
    org: &Org,
    user_id: i64,
    from: civil::Date,
    to: civil::Date,
) -> rusqlite::Result<Totals> {
    let tz = period::tz_of(org);
    let target = org::target_plan(conn, user_id)?;
    let (start, _) = period::day_bounds(from, &tz);
    let (_, end) = period::day_bounds(to, &tz);
    // `now` only matters for a running entry, and those are left out.
    let views = crate::entries::list_range(conn, org.id, user_id, start, end, end)?;
    let work: Vec<WorkLine> = views
        .iter()
        .filter(|v| v.entry.end.is_some())
        .map(|v| WorkLine {
            date: period::local_date(v.entry.start, &tz),
            project_id: v.entry.project_id,
            counts: v.project.as_ref().is_some_and(|p| p.counts_toward_target),
            seconds: v.net_s,
        })
        .collect();
    let absences = absence_lines(conn, org.id, user_id, from, to)?;
    Ok(totals(
        &work,
        &absences,
        &target,
        from,
        to,
        org.holiday_calendar,
    ))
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
            full_day: false,
        }];
        let t = totals(
            &w,
            &a,
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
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
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::Norway,
        );
        assert_eq!(t.target_s, Some(22 * H + 1800));
        assert_eq!(t.deviation_s, Some(0));
        // Working on Good Friday as well gives a plus.
        let mut more = w.clone();
        more.push(work((2026, 4, 3), Some(1), true, 2 * H));
        let t = totals(
            &more,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::Norway,
        );
        assert_eq!(t.deviation_s, Some(2 * H));
        // Without the calendar the same week is 15 hours short.
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
        assert_eq!(t.deviation_s, Some(-15 * H));
    }

    #[test]
    fn work_without_project_is_other() {
        let (from, to) = week();
        let w = [work(WEEK_FROM, None, true, 3 * H)];
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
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
                full_day: false,
            },
            AbsenceLine {
                date: date(2026, 12, 9),
                kind: AbsenceKind::Sickness,
                minutes: 60,
                full_day: false,
            },
        ];
        let t = totals(
            &[],
            &a,
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
        assert_eq!((t.sickness_s, t.holiday_s), (8 * H + 1800, 0));
        assert_eq!(t.sum_s(), 8 * H + 1800);
    }

    #[test]
    fn home_work_counts_toward_target() {
        let (from, to) = week();
        let w: Vec<_> = (7..=11)
            .map(|d| work((2026, 12, d), Some(7), true, 7 * H + 1800))
            .collect();
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
        assert_eq!(t.counted_s, 37 * H + 1800);
        assert_eq!(t.deviation_s, Some(0));
    }

    #[test]
    fn no_target_means_no_deviation() {
        let (from, to) = week();
        let w = [work(WEEK_FROM, Some(1), true, H)];
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(None),
            from,
            to,
            HolidayCalendar::None,
        );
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
        let t = totals(
            &w,
            &[],
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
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
            &TargetPlan::none(),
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
        let mk = |d, minutes, full_day| AbsenceLine {
            date: date(2026, 6, d),
            kind: AbsenceKind::Holiday,
            minutes,
            full_day,
        };
        let lines = [
            mk(1, 450, true),
            mk(2, 450, true),
            mk(3, 450, true),
            mk(4, 225, false),
        ];
        let b = vacation_balance(25, &TargetPlan::fixed(Some(2250)), 2026, &lines).unwrap();
        assert_eq!(b.used_days(), 3.5);
        assert_eq!(b.left_days(), 21.5);
        assert_eq!(b.total_days, 25);
    }

    #[test]
    fn full_days_do_not_drift_when_the_target_changes() {
        // Three full days saved at 37,5 h a week (450 min each) and half a
        // day at the new target, 30 h a week (a day is 360 min).
        let mk = |d, minutes, full_day| AbsenceLine {
            date: date(2026, 6, d),
            kind: AbsenceKind::Holiday,
            minutes,
            full_day,
        };
        let lines = [
            mk(1, 450, true),
            mk(2, 450, true),
            mk(3, 450, true),
            mk(4, 180, false),
        ];
        let b = vacation_balance(25, &TargetPlan::fixed(Some(1800)), 2026, &lines).unwrap();
        assert_eq!(b.used_days(), 3.5);
        assert_eq!(b.left_days(), 21.5);
    }

    #[test]
    fn a_week_of_full_holiday_days_has_no_deviation() {
        // 37,5 h is 450 minutes a day, exactly: five days are the target.
        let (from, to) = week();
        let a: Vec<_> = (7..=11)
            .map(|d| AbsenceLine {
                date: date(2026, 12, d),
                kind: AbsenceKind::Holiday,
                minutes: period::day_target_minutes(2250),
                full_day: true,
            })
            .collect();
        let t = totals(
            &[],
            &a,
            &TargetPlan::fixed(Some(2250)),
            from,
            to,
            HolidayCalendar::None,
        );
        assert_eq!(t.deviation_s, Some(0));
        assert_eq!(period::fmt_hours(t.deviation_s.unwrap()), "0,00");
    }

    #[test]
    fn vacation_balance_is_per_calendar_year_and_holiday_only() {
        let lines = [
            AbsenceLine {
                date: date(2025, 12, 31),
                kind: AbsenceKind::Holiday,
                minutes: 450,
                full_day: false,
            },
            AbsenceLine {
                date: date(2026, 1, 1),
                kind: AbsenceKind::Holiday,
                minutes: 450,
                full_day: false,
            },
            AbsenceLine {
                date: date(2026, 12, 31),
                kind: AbsenceKind::Holiday,
                minutes: 450,
                full_day: false,
            },
            AbsenceLine {
                date: date(2027, 1, 1),
                kind: AbsenceKind::Holiday,
                minutes: 450,
                full_day: false,
            },
            AbsenceLine {
                date: date(2026, 3, 2),
                kind: AbsenceKind::Sickness,
                minutes: 450,
                full_day: false,
            },
        ];
        let b = vacation_balance(25, &TargetPlan::fixed(Some(2250)), 2026, &lines).unwrap();
        assert_eq!(b.used_days(), 2.0);
        assert_eq!(b.left_days(), 23.0);
    }

    #[test]
    fn vacation_balance_can_go_negative_and_needs_a_target() {
        let lines = [AbsenceLine {
            date: date(2026, 6, 1),
            kind: AbsenceKind::Holiday,
            minutes: 450,
            full_day: false,
        }];
        assert_eq!(
            vacation_balance(0, &TargetPlan::fixed(Some(2250)), 2026, &lines)
                .unwrap()
                .left_days(),
            -1.0
        );
        // Without a weekly target a day has no length: no balance, not a full one.
        assert_eq!(
            vacation_balance(25, &TargetPlan::fixed(None), 2026, &lines),
            None
        );
        assert_eq!(
            vacation_balance(25, &TargetPlan::fixed(Some(0)), 2026, &lines),
            None
        );
        assert_eq!(
            vacation_balance(25, &TargetPlan::fixed(Some(4)), 2026, &lines),
            None
        );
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
