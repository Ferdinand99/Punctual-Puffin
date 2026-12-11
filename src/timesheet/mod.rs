//! The timesheet: one person's time for a period, laid out by ISO week and
//! day, with the sums for each week and for the period, the hours per
//! project and the vacation balance. [`build`] makes the model; the page
//! (`pages`) shows it and `docx` writes it as a Word file, always in
//! Norwegian.
//!
//! The sums come from the same lines as `summary::load_range` (finished
//! entries on the local day they start, the absences, the weekly target in
//! effect on each day and the organisation's public holidays), so the
//! timesheet never disagrees with the rest of the app. Every sum is made from
//! seconds; rounding happens only when a number is written, so three rows of
//! 7 h 20 min (each shown as 7,33) add up to 22,00.

pub mod docx;
pub mod pages;

use std::collections::{BTreeMap, HashMap};

use jiff::civil::{self, Weekday};
use jiff::{Timestamp, Zoned};
use rusqlite::{Connection, OptionalExtension, params};
use vole_kit::i18n::{self, Lang};

use crate::absences::{self, Absence};
use crate::db::{ReviewReason, Source, Status};
use crate::entries::{self, EntryView};
use crate::org::{self, Org};
use crate::period::{self, IsoWeek, TargetPlan};
use crate::summary::{self, AbsenceKind, AbsenceLine, Totals, VacationBalance, WorkLine};

/// The longest period a timesheet covers, in days.
pub const MAX_DAYS: i64 = 366;

/// What the person chose for the file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// A line for the date and a signature at the end (off by default).
    pub signature: bool,
}

/// One person's timesheet for the days `from` to `to` (both included).
#[derive(Debug, Clone, PartialEq)]
pub struct Timesheet {
    /// The person's display name.
    pub person: String,
    pub from: civil::Date,
    pub to: civil::Date,
    /// The weekly target in minutes when it is the same on every day of the
    /// period; `None` when there is none or it changes (see
    /// [`target_varies`](Self::target_varies)).
    pub weekly_target_min: Option<i64>,
    /// The weekly target changes inside the period: each week shows its own.
    pub target_varies: bool,
    pub weeks: Vec<WeekBlock>,
    /// Hours per project (finished work), most hours first.
    pub projects: Vec<ProjectTotal>,
    pub totals: Totals,
    /// Entries and absences in the period that need a look.
    pub needs_review: usize,
    /// Entries in the period that are still running (not in the sums).
    pub running: usize,
    /// What needs a look or is running, for the warning before an export.
    pub unchecked: Vec<Unchecked>,
    /// Days with a full day of absence and logged work as well. Allowed, but
    /// worth a second look before the sheet is handed in.
    pub conflict_days: Vec<civil::Date>,
    /// Days with a full day of absence on what is now a public holiday (the
    /// calendar was switched on after it was booked): the day is not part
    /// of the target, but the absence still counts, as in `summary`.
    pub holiday_absence_days: Vec<civil::Date>,
    /// The vacation balance of each calendar year the period touches.
    pub vacation: Vec<VacationYear>,
    pub signature: bool,
    /// When the sheet was made, in the organisation's time zone.
    pub generated_at: Zoned,
}

impl Timesheet {
    /// Whether the sheet is a draft: something needs a look or is running.
    pub fn is_draft(&self) -> bool {
        self.needs_review > 0 || self.running > 0
    }

    /// Whether the person should be asked before an export: a draft, a
    /// day with both a full day of absence and work, or a full day of
    /// absence on a public holiday.
    pub fn needs_confirm(&self) -> bool {
        self.is_draft() || !self.conflict_days.is_empty() || !self.holiday_absence_days.is_empty()
    }
}

/// One ISO week of the period.
#[derive(Debug, Clone, PartialEq)]
pub struct WeekBlock {
    pub week: IsoWeek,
    /// The first and last day of the week inside the period.
    pub first: civil::Date,
    pub last: civil::Date,
    /// Monday to Friday inside the period (5 for a whole week).
    pub weekdays_in_period: u8,
    /// Of those, the public holidays in the organisation's calendar (they
    /// are not part of the target).
    pub holidays_in_period: u8,
    /// The weekly target in effect on the week's first day in the period.
    pub weekly_target_min: Option<i64>,
    /// Monday to Friday always; Saturday and Sunday only with rows.
    pub days: Vec<DayBlock>,
    pub totals: Totals,
}

/// One day.
#[derive(Debug, Clone, PartialEq)]
pub struct DayBlock {
    pub date: civil::Date,
    /// Absences first, then work by start.
    pub rows: Vec<Row>,
    /// Finished work on projects that count toward the target.
    pub work_s: i64,
    /// Other finished work: no project, or a project that does not count.
    pub other_s: i64,
    /// Holiday and sickness.
    pub absence_s: i64,
    /// A public holiday in the organisation's calendar.
    pub holiday: bool,
    /// A full day of absence and logged work on the same day.
    pub conflict: bool,
    /// A full day of absence on a public holiday.
    pub holiday_absence: bool,
}

impl DayBlock {
    /// What the day adds toward the target: counted work and absence.
    pub fn sum_s(&self) -> i64 {
        self.work_s + self.absence_s
    }

    /// Work was logged, but none of it counts toward the target.
    pub fn only_uncounted(&self) -> bool {
        self.work_s == 0 && self.absence_s == 0 && self.other_s > 0
    }
}

/// One row of a day.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Work {
        /// The project's name; `None` without a project.
        project: Option<String>,
        /// The project counts toward the weekly target.
        counts: bool,
        /// Local clock times, `08:00`; an end on the next day gets ` (+1)`;
        /// a running entry has no end.
        from: String,
        to: String,
        /// Minutes of breaks (rounded).
        break_min: i64,
        /// Net seconds; 0 while the entry runs.
        seconds: i64,
        description: String,
        marks: Vec<Mark>,
    },
    Absence {
        kind: AbsenceKind,
        full_day: bool,
        seconds: i64,
        note: String,
        marks: Vec<Mark>,
    },
}

/// A note on a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    /// Made by automation: a zone, a workout or an import.
    Automatic(Source),
    NeedsReview(Option<ReviewReason>),
    /// Last changed by another person (by name).
    EditedBy(String),
    /// Work that does not count toward the weekly target.
    NotCounted,
    /// Still running: not in the sums.
    Running,
}

/// The hours of one project in the period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTotal {
    /// `None` for work without a project.
    pub name: Option<String>,
    pub seconds: i64,
    pub counts: bool,
}

/// Something in the period that needs a look or is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unchecked {
    pub date: civil::Date,
    /// For an entry: the project (`None` without one) and its times.
    pub project: Option<String>,
    pub from: String,
    pub to: String,
    /// For an absence: its kind.
    pub absence: Option<AbsenceKind>,
    /// Why it needs a look; `None` for a running entry that does not.
    pub reason: Option<ReviewReason>,
    pub running: bool,
}

/// The vacation balance of one calendar year at the end of the period (or
/// at the end of the year, for a year the period goes past).
#[derive(Debug, Clone, PartialEq)]
pub struct VacationYear {
    pub year: i16,
    /// The last day counted: holiday after it is planned, not used.
    pub as_of: civil::Date,
    pub total_days: i64,
    /// Holiday up to `as_of`; `None` when the year has no weekly target to
    /// measure it with.
    pub balance: Option<VacationBalance>,
    /// Holiday booked after `as_of` in the same year, in days.
    pub planned_days: f64,
}

/// Why a period is not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodError {
    /// The end is before the start.
    Reversed,
    /// Longer than [`MAX_DAYS`].
    TooLong,
}

/// Checks a period: `from` not after `to`, at most [`MAX_DAYS`] days.
pub fn check_period(from: civil::Date, to: civil::Date) -> Result<(), PeriodError> {
    if to < from {
        return Err(PeriodError::Reversed);
    }
    let days = (to - from).get_days() as i64 + 1;
    if days > MAX_DAYS {
        return Err(PeriodError::TooLong);
    }
    Ok(())
}

fn user_name(conn: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT CASE WHEN TRIM(display_name) = '' THEN username ELSE display_name END
           FROM users WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )
    .optional()
}

fn is_weekend(d: civil::Date) -> bool {
    matches!(d.weekday(), Weekday::Saturday | Weekday::Sunday)
}

/// Every day from `from` to `to`.
fn days_of(from: civil::Date, to: civil::Date) -> Vec<civil::Date> {
    let mut out = Vec::new();
    let mut d = from;
    while d <= to {
        out.push(d);
        match d.tomorrow() {
            Ok(next) => d = next,
            Err(_) => break,
        }
    }
    out
}

/// Whether the weekly target is the same on every day of the period; the
/// target then.
fn steady_target(plan: &TargetPlan, from: civil::Date, to: civil::Date) -> (Option<i64>, bool) {
    let first = plan.at(from);
    let varies = days_of(from, to).iter().any(|d| plan.at(*d) != first);
    (if varies { None } else { first }, varies)
}

fn review_of(status: Status, reason: Option<ReviewReason>) -> Option<Mark> {
    (status == Status::NeedsReview).then_some(Mark::NeedsReview(reason))
}

/// The marks of a work row, in the order they are written.
fn work_marks(
    v: &EntryView,
    user_id: i64,
    names: &HashMap<i64, String>,
    counts: bool,
) -> Vec<Mark> {
    let e = &v.entry;
    let mut marks = Vec::new();
    if e.end.is_none() {
        marks.push(Mark::Running);
    }
    if entries::is_automatic(e.source) {
        marks.push(Mark::Automatic(e.source));
    }
    if let Some(m) = review_of(e.status, e.review_reason) {
        marks.push(m);
    }
    if let Some(name) = e
        .updated_by
        .filter(|id| *id != user_id)
        .and_then(|id| names.get(&id))
    {
        marks.push(Mark::EditedBy(name.clone()));
    }
    if !counts {
        marks.push(Mark::NotCounted);
    }
    marks
}

/// `HH:MM` for the start and the end of an entry; an end on a later local
/// day gets ` (+1)`, a running entry has no end.
fn clock_times(v: &EntryView, tz: &jiff::tz::TimeZone) -> (String, String) {
    let e = &v.entry;
    let from = period::fmt_hm(e.start, tz);
    let to = match e.end {
        None => String::new(),
        Some(end) if period::local_date(end, tz) != period::local_date(e.start, tz) => {
            // A no-break space: the marker stays with its time.
            format!("{}\u{a0}(+1)", period::fmt_hm(end, tz))
        }
        Some(end) => period::fmt_hm(end, tz),
    };
    (from, to)
}

/// The timesheet of `user_id` for the days `from` to `to` (both included),
/// made at `now`. The caller checks access and the period
/// ([`check_period`]).
pub fn build(
    conn: &Connection,
    org: &Org,
    user_id: i64,
    from: civil::Date,
    to: civil::Date,
    now: Timestamp,
    opts: Options,
) -> rusqlite::Result<Timesheet> {
    let tz = period::tz_of(org);
    let cal = org.holiday_calendar;
    let member = org::ensure_member(conn, user_id)?;
    let plan = org::target_plan(conn, user_id)?;
    let (start, _) = period::day_bounds(from, &tz);
    let (_, end) = period::day_bounds(to, &tz);
    let views = entries::list_range(conn, org.id, user_id, start, end, now)?;
    let absent = absences::list_range(conn, org.id, user_id, from, to)?;

    // The names of other people who changed an entry last.
    let mut names: HashMap<i64, String> = HashMap::new();
    for id in views
        .iter()
        .filter_map(|v| v.entry.updated_by)
        .filter(|id| *id != user_id)
    {
        if let std::collections::hash_map::Entry::Vacant(slot) = names.entry(id)
            && let Some(name) = user_name(conn, id)?
        {
            slot.insert(name);
        }
    }

    // The same lines `summary::load_range` sums: finished entries only.
    let finished: Vec<&EntryView> = views.iter().filter(|v| v.entry.end.is_some()).collect();
    let work: Vec<WorkLine> = finished
        .iter()
        .map(|v| WorkLine {
            date: period::local_date(v.entry.start, &tz),
            project_id: v.entry.project_id,
            counts: v.project.as_ref().is_some_and(|p| p.counts_toward_target),
            seconds: v.net_s,
        })
        .collect();
    let absence_lines: Vec<AbsenceLine> = absent.iter().map(Absence::line).collect();
    let totals = summary::totals(&work, &absence_lines, &plan, from, to, cal);

    // Rows per day: absences first, then work by start.
    let mut rows: BTreeMap<civil::Date, Vec<Row>> = BTreeMap::new();
    let mut unchecked = Vec::new();
    for a in &absent {
        // An absence another person changed says so in its review reason.
        let marks: Vec<Mark> = review_of(a.status, a.review_reason).into_iter().collect();
        if a.status == Status::NeedsReview {
            unchecked.push(Unchecked {
                date: a.day,
                project: None,
                from: String::new(),
                to: String::new(),
                absence: Some(a.kind),
                reason: a.review_reason,
                running: false,
            });
        }
        rows.entry(a.day).or_default().push(Row::Absence {
            kind: a.kind,
            full_day: a.full_day,
            seconds: a.minutes * 60,
            note: a.note.clone(),
            marks,
        });
    }
    let (mut needs_review, mut running) = (
        absent
            .iter()
            .filter(|a| a.status == Status::NeedsReview)
            .count(),
        0,
    );
    for v in &views {
        let e = &v.entry;
        let date = period::local_date(e.start, &tz);
        let counts =
            e.project_id.is_some() && v.project.as_ref().is_some_and(|p| p.counts_toward_target);
        let (from_hm, to_hm) = clock_times(v, &tz);
        let (seconds, break_min) = match e.end {
            Some(end) => {
                let gross = end.as_second() - e.start.as_second();
                let break_s = (gross - v.net_s).max(0);
                (v.net_s, (break_s + 30) / 60)
            }
            None => (0, 0),
        };
        if e.status == Status::NeedsReview {
            needs_review += 1;
        }
        if e.end.is_none() {
            running += 1;
        }
        if e.status == Status::NeedsReview || e.end.is_none() {
            unchecked.push(Unchecked {
                date,
                project: v.project.as_ref().map(|p| p.name.clone()),
                from: from_hm.clone(),
                to: to_hm.clone(),
                absence: None,
                reason: (e.status == Status::NeedsReview)
                    .then_some(e.review_reason)
                    .flatten(),
                running: e.end.is_none(),
            });
        }
        rows.entry(date).or_default().push(Row::Work {
            project: v.project.as_ref().map(|p| p.name.clone()),
            counts,
            from: from_hm,
            to: to_hm,
            break_min,
            seconds,
            description: e.description.clone(),
            marks: work_marks(v, user_id, &names, counts),
        });
    }
    unchecked.sort_by_key(|u| u.date);

    // Days and weeks.
    let mut weeks: Vec<WeekBlock> = Vec::new();
    let mut conflict_days = Vec::new();
    let mut holiday_absence_days = Vec::new();
    for d in days_of(from, to) {
        let week = period::iso_week(d);
        if weeks.last().is_none_or(|w| w.week != week) {
            weeks.push(WeekBlock {
                week,
                first: d,
                last: d,
                weekdays_in_period: 0,
                holidays_in_period: 0,
                weekly_target_min: plan.at(d),
                days: Vec::new(),
                totals: summary::totals(&[], &[], &TargetPlan::none(), d, d, cal),
            });
        }
        let block = weeks.last_mut().expect("a week was just pushed");
        block.last = d;
        if !is_weekend(d) {
            block.weekdays_in_period += 1;
            if period::is_holiday(cal, d) {
                block.holidays_in_period += 1;
            }
        }
        let day_rows = rows.remove(&d).unwrap_or_default();
        if is_weekend(d) && day_rows.is_empty() {
            continue;
        }
        let day = summary::totals(&work, &absence_lines, &TargetPlan::none(), d, d, cal);
        let full_absence = absent.iter().any(|a| a.day == d && a.full_day);
        let worked = views
            .iter()
            .any(|v| period::local_date(v.entry.start, &tz) == d);
        let conflict = full_absence && worked;
        if conflict {
            conflict_days.push(d);
        }
        let holiday = period::is_holiday(cal, d);
        let holiday_absence = full_absence && holiday;
        if holiday_absence {
            holiday_absence_days.push(d);
        }
        block.days.push(DayBlock {
            date: d,
            rows: day_rows,
            work_s: day.counted_s,
            other_s: day.other_s,
            absence_s: day.holiday_s + day.sickness_s,
            holiday,
            conflict,
            holiday_absence,
        });
    }
    for w in &mut weeks {
        w.totals = summary::totals(&work, &absence_lines, &plan, w.first, w.last, cal);
    }

    // Hours per project, most first.
    let mut per_project: BTreeMap<Option<i64>, ProjectTotal> = BTreeMap::new();
    for v in &finished {
        let counts = v.entry.project_id.is_some()
            && v.project.as_ref().is_some_and(|p| p.counts_toward_target);
        let slot = per_project
            .entry(v.entry.project_id)
            .or_insert_with(|| ProjectTotal {
                name: v.project.as_ref().map(|p| p.name.clone()),
                seconds: 0,
                counts,
            });
        slot.seconds += v.net_s;
    }
    let mut projects: Vec<ProjectTotal> = per_project.into_values().collect();
    projects.sort_by(|a, b| {
        b.seconds
            .cmp(&a.seconds)
            .then_with(|| a.name.is_none().cmp(&b.name.is_none()))
            .then_with(|| a.name.cmp(&b.name))
    });

    // The vacation balance of each year the period touches, at the end of
    // the period: holiday booked after it is planned, not used.
    let mut vacation = Vec::new();
    for year in from.year()..=to.year() {
        let year_end = civil::date(year, 12, 31);
        let as_of = to.min(year_end);
        let lines =
            summary::absence_lines(conn, org.id, user_id, civil::date(year, 1, 1), year_end)?;
        let (used, later): (Vec<AbsenceLine>, Vec<AbsenceLine>) =
            lines.into_iter().partition(|l| l.date <= as_of);
        let total_days = org::vacation_days(conn, user_id, year)?;
        let planned_days = summary::vacation_balance(total_days, &plan, year, &later)
            .map_or(0.0, |b| b.used_days());
        vacation.push(VacationYear {
            year,
            as_of,
            total_days,
            balance: summary::vacation_balance(total_days, &plan, year, &used),
            planned_days,
        });
    }

    let (weekly_target_min, target_varies) = steady_target(&plan, from, to);
    Ok(Timesheet {
        person: member.display_name,
        from,
        to,
        weekly_target_min,
        target_varies,
        weeks,
        projects,
        totals,
        needs_review,
        running,
        unchecked,
        conflict_days,
        holiday_absence_days,
        vacation,
        signature: opts.signature,
        generated_at: now.to_zoned(tz),
    })
}

// ---------------------------------------------------------------------------
// Words: shared by the page (the person's language) and the Word file
// (always Norwegian)
// ---------------------------------------------------------------------------

fn tx(lang: Lang, key: &'static str) -> &'static str {
    i18n::t_in(lang, key)
}

fn txf(lang: Lang, key: &'static str, args: &[(&str, &str)]) -> String {
    i18n::interpolate(tx(lang, key), args)
}

/// `07.12.`
fn day_month(d: civil::Date) -> String {
    format!("{:02}.{:02}.", d.day(), d.month())
}

/// `07.12.–13.12.2026`, or with both years when they differ.
pub fn span(from: civil::Date, to: civil::Date) -> String {
    if from.year() == to.year() {
        format!("{}\u{2013}{}", day_month(from), period::fmt_date_nb(to))
    } else {
        format!(
            "{}\u{2013}{}",
            period::fmt_date_nb(from),
            period::fmt_date_nb(to)
        )
    }
}

/// `Uke 50 (07.12.–13.12.2026)`: the week and its days in the period.
pub fn week_title(lang: Lang, w: &WeekBlock) -> String {
    txf(
        lang,
        "sheet.week",
        &[
            ("week", &w.week.week().to_string()),
            ("dates", &span(w.first, w.last)),
        ],
    )
}

/// Hours with a sign for a deviation: `+1,50`, `−2,00`, `0,00`.
pub fn signed_hours(seconds: i64) -> String {
    let text = period::fmt_hours(seconds);
    if seconds > 0 && text != "0,00" {
        format!("+{text}")
    } else {
        text
    }
}

/// A mark in words.
pub fn mark_text(lang: Lang, m: &Mark) -> String {
    match m {
        Mark::Automatic(Source::Zone) => tx(lang, "sheet.mark_zone").to_string(),
        Mark::Automatic(Source::Workout) => tx(lang, "sheet.mark_workout").to_string(),
        Mark::Automatic(_) => tx(lang, "sheet.mark_import").to_string(),
        Mark::NeedsReview(_) => tx(lang, "sheet.mark_review").to_string(),
        Mark::EditedBy(name) => txf(lang, "sheet.mark_edited", &[("name", name)]),
        Mark::NotCounted => tx(lang, "sheet.mark_not_counted").to_string(),
        Mark::Running => tx(lang, "sheet.mark_running").to_string(),
    }
}

/// The note column: the description or note, then the marks.
pub fn note_text(lang: Lang, text: &str, marks: &[Mark]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim().to_string());
    }
    parts.extend(marks.iter().map(|m| mark_text(lang, m)));
    parts.join(". ")
}

/// `Ferie`, `Sykdom – hel dag`.
pub fn kind_text(lang: Lang, kind: AbsenceKind, full_day: bool) -> String {
    let name = match kind {
        AbsenceKind::Holiday => tx(lang, "sheet.holiday"),
        AbsenceKind::Sickness => tx(lang, "sheet.sickness"),
    };
    if full_day {
        format!("{name}{}", tx(lang, "sheet.full_day"))
    } else {
        name.to_string()
    }
}

/// The name of a project, or "no project".
pub fn project_text(lang: Lang, name: Option<&str>) -> String {
    name.map_or_else(|| tx(lang, "sheet.no_project").to_string(), str::to_string)
}

/// One line of sums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumLine {
    pub label: String,
    pub value: String,
    /// The sum and the deviation stand out.
    pub strong: bool,
    /// `text-ok` / `text-bad` for a deviation; empty otherwise.
    pub class: &'static str,
}

/// The sums of a week (`partial`: the weekdays of a partial week) or of the
/// whole period: work, holiday, sickness, sum, and with a target the target
/// and the deviation; other work when there is some.
pub fn sum_lines(lang: Lang, totals: &Totals, days: Option<TargetDays>) -> Vec<SumLine> {
    let line = |label: String, seconds: i64, strong: bool| SumLine {
        label,
        value: period::fmt_hours(seconds),
        strong,
        class: "",
    };
    let mut out = vec![
        line(tx(lang, "sheet.sum_work").into(), totals.counted_s, false),
        line(
            tx(lang, "sheet.sum_holiday").into(),
            totals.holiday_s,
            false,
        ),
        line(
            tx(lang, "sheet.sum_sickness").into(),
            totals.sickness_s,
            false,
        ),
        line(tx(lang, "sheet.sum_total").into(), totals.sum_s(), true),
    ];
    if let (Some(target), Some(dev)) = (totals.target_s, totals.deviation_s) {
        let label = match days {
            None => tx(lang, "sheet.period_target").to_string(),
            Some(d) => target_label(lang, d),
        };
        out.push(line(label, target, false));
        out.push(SumLine {
            label: tx(lang, "sheet.sum_deviation").into(),
            value: signed_hours(dev),
            strong: true,
            class: if dev >= 0 { "text-ok" } else { "text-bad" },
        });
    }
    if totals.other_s > 0 {
        out.push(line(
            tx(lang, "sheet.sum_other").into(),
            totals.other_s,
            false,
        ));
    }
    out
}

/// The days of a week the target is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetDays {
    /// Monday to Friday inside the period.
    pub weekdays: u8,
    /// Of those, public holidays (not part of the target).
    pub holidays: u8,
}

/// The target days of a week, for [`sum_lines`].
pub fn target_days(w: &WeekBlock) -> TargetDays {
    TargetDays {
        weekdays: w.weekdays_in_period,
        holidays: w.holidays_in_period,
    }
}

/// `Ukemål`, `Ukemål (3 av 5 dager)`, `Ukemål (1 av 5 dager, 1 helligdag)`
/// or, for a whole week with a holiday, `Ukemål (4 dager, 1 helligdag)`: the
/// days counted are the working days the target is made of.
pub fn target_label(lang: Lang, d: TargetDays) -> String {
    let work = d.weekdays.saturating_sub(d.holidays).to_string();
    let holidays = i18n::tn_in(lang, "sheet.holidays", i64::from(d.holidays));
    match (d.weekdays >= 5, d.holidays > 0) {
        (true, false) => tx(lang, "sheet.sum_target").to_string(),
        (true, true) => txf(
            lang,
            "sheet.sum_target_holidays",
            &[("days", &work), ("holidays", &holidays)],
        ),
        (false, false) => txf(lang, "sheet.sum_target_partial", &[("days", &work)]),
        (false, true) => txf(
            lang,
            "sheet.sum_target_partial_holidays",
            &[("days", &work), ("holidays", &holidays)],
        ),
    }
}

/// `Ferie 2026 per 13.12.2026: brukt 3,5, igjen 21,5 av 25 dager.` and,
/// when holiday is booked later in the year, `Planlagt senere: 2 dager.`;
/// `None` when the year has no weekly target to measure it with. `date` is
/// `as_of` written the way the caller writes dates.
pub fn vacation_line(lang: Lang, v: &VacationYear, date: &str) -> Option<String> {
    let b = v.balance?;
    let mut line = txf(
        lang,
        "sheet.vacation",
        &[
            ("year", &v.year.to_string()),
            ("date", date),
            ("used", &summary::fmt_days(b.used_days())),
            ("total", &v.total_days.to_string()),
            ("left", &summary::fmt_days(b.left_days())),
        ],
    );
    if v.planned_days > 0.0 {
        line.push(' ');
        // "1 dag", but "0,5 dager" and "1,5 dager".
        let key = if v.planned_days == 1.0 {
            "sheet.vacation_planned_one"
        } else {
            "sheet.vacation_planned"
        };
        line.push_str(&txf(
            lang,
            key,
            &[("planned", &summary::fmt_days(v.planned_days))],
        ));
    }
    Some(line)
}

/// A file name part from a display name: lower case ASCII letters and
/// digits, Norwegian letters spelled out, anything else a dash.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        let part: &str = match c {
            'æ' => "ae",
            'ø' => "o",
            'å' => "a",
            'ä' => "a",
            'ö' => "o",
            'ü' => "u",
            'é' | 'è' | 'ê' => "e",
            c if c.is_ascii_alphanumeric() => {
                out.push(c);
                continue;
            }
            _ => "-",
        };
        out.push_str(part);
    }
    let mut slug = String::new();
    for part in out.split('-').filter(|p| !p.is_empty()) {
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(part);
    }
    if slug.is_empty() {
        "person".to_string()
    } else {
        slug
    }
}

/// The file name of the Word file: `timeliste-<name>-<from>-<to>.docx`.
pub fn file_name(ts: &Timesheet) -> String {
    format!("timeliste-{}-{}-{}.docx", slug(&ts.person), ts.from, ts.to)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn deviations_carry_a_sign() {
        assert_eq!(signed_hours(5400), "+1,50");
        assert_eq!(signed_hours(-7200), "\u{2212}2,00");
        assert_eq!(signed_hours(0), "0,00");
        assert_eq!(signed_hours(10), "0,00");
    }

    #[test]
    fn spans_name_the_year_once_or_twice() {
        assert_eq!(
            span(date(2026, 12, 7), date(2026, 12, 13)),
            "07.12.\u{2013}13.12.2026"
        );
        assert_eq!(
            span(date(2026, 12, 28), date(2027, 1, 3)),
            "28.12.2026\u{2013}03.01.2027"
        );
    }

    #[test]
    fn slug_spells_out_norwegian_letters() {
        assert_eq!(slug("Åse Ødegård"), "ase-odegard");
        assert_eq!(slug("  Bjørn  Ærlig "), "bjorn-aerlig");
        assert_eq!(slug("alice"), "alice");
        assert_eq!(slug("../\"x\""), "x");
        assert_eq!(slug("???"), "person");
    }

    #[test]
    fn periods_are_checked() {
        assert_eq!(check_period(date(2026, 12, 7), date(2026, 12, 7)), Ok(()));
        assert_eq!(
            check_period(date(2026, 12, 8), date(2026, 12, 7)),
            Err(PeriodError::Reversed)
        );
        assert_eq!(check_period(date(2026, 1, 1), date(2026, 12, 31)), Ok(()));
        assert_eq!(check_period(date(2024, 1, 1), date(2024, 12, 31)), Ok(()));
        assert_eq!(
            check_period(date(2026, 1, 1), date(2027, 1, 2)),
            Err(PeriodError::TooLong)
        );
    }

    #[test]
    fn a_steady_target_is_named_and_a_change_is_not() {
        let plan = TargetPlan::new(vec![
            (date(2026, 1, 5), Some(2250)),
            (date(2026, 6, 1), Some(1800)),
        ]);
        assert_eq!(
            steady_target(&plan, date(2026, 3, 2), date(2026, 3, 8)),
            (Some(2250), false)
        );
        assert_eq!(
            steady_target(&plan, date(2026, 5, 25), date(2026, 6, 7)),
            (None, true)
        );
        assert_eq!(
            steady_target(&TargetPlan::none(), date(2026, 3, 2), date(2026, 3, 8)),
            (None, false)
        );
    }
}
