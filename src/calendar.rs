//! The calendar: a week as a grid of 15-minute slots, and a month day by day.
//!
//! - `GET /calendar?week=YYYY-Www&user=` is the week: seven columns, the
//!   hours 06 to 22 (more when an entry lies outside them), each entry a block
//!   placed by the local clock, absence as a band under the day's heading, and
//!   a link on every empty slot to a new entry at that time. Under 640 px the
//!   week is a list per day instead.
//! - `GET /calendar?month=YYYY-MM&user=` is the month: every day with its
//!   hours, its absence and a mark when something needs a look.
//!
//! A block sits where the wall clock was: on the day the clocks change, 03:00
//! to 04:00 is slots 12 to 16 whether the day has 23, 24 or 25 hours. An entry
//! that ends on a later day is cut at midnight and marked with an arrow; like
//! everywhere else, an entry belongs to the day it starts on. The numbers come
//! from [`summary::totals`].
//!
//! The grid is the wall clock: on the day the clocks change, a block is as
//! long as the clock says (an entry from 01:30 to 03:30 across the missing
//! hour is drawn two hours long, though it is one hour of work), and the day
//! still has 96 slots. Overlap (blocks side by side) is decided on exact
//! seconds, not on slots: entries that follow each other do not share a lane.
//! Sums count finished entries only, as `summary::load_range` does; a running
//! entry's time so far is shown next to them.
//!
//! A person sees their own calendar; an administrator who may see everyone's
//! time picks the person with `?user=<id>` (`crate::access`). Anyone else's
//! calendar is "not found". A viewer reads: no link to a new entry.

use std::collections::HashMap;

use askama::Template;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan as _, civil};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::PageCtx;
use vole_kit::state::Core;

use crate::Puffin;
use crate::absences::{self, Absence, AbsenceRow};
use crate::access::{self, Picker, Shown};
use crate::db::{ReviewReason, Status};
use crate::entries::pages::{EntryRow, WeekStrip, row_of};
use crate::entries::{EntryView, list_range};
use crate::org::{self, ORG_ID, Org};
use crate::period::{self, HolidayCalendar, IsoWeek, TargetPlan};
use crate::review;
use crate::summary::{self, AbsenceKind, AbsenceLine, Totals, WorkLine};
use crate::tags;

/// Slots in a day: 15 minutes each, counted from local midnight.
pub const DAY_SLOTS: u16 = 96;
/// The first hour shown, unless an entry starts earlier.
pub const FIRST_HOUR: u16 = 6;
/// The hour at which the grid ends, unless an entry ends later.
pub const LAST_HOUR: u16 = 22;

const SLOT_SECONDS: i64 = 15 * 60;
const DAY_SECONDS: i64 = 24 * 3600;

/// The routes of the calendar.
pub fn router() -> Router<Core> {
    Router::new().route("/calendar", on_get(page))
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

/// One entry on the week's grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub entry_id: i64,
    /// 0 is Monday.
    pub day: u8,
    /// Slots of 15 minutes from local midnight, 0 to 96 (the wall clock: the
    /// day that has 23 or 25 hours still has 96 slots).
    pub start_slot: u16,
    pub end_slot: u16,
    /// The same on the wall clock in seconds from local midnight (what
    /// overlap is decided on); the end is at most 86400.
    pub start_s: i64,
    pub end_s: i64,
    /// The project's name; empty without a project.
    pub label: String,
    /// The project's colour name; empty without a project.
    pub color: String,
    /// The entry needs a look.
    pub review: bool,
    /// The entry ends on a later day (at midnight or after it); the block
    /// stops at 96 and is drawn with an arrow.
    pub clipped: bool,
    pub description: String,
    /// The entry has no end yet: the block runs up to now.
    pub running: bool,
    pub reason: Option<ReviewReason>,
    /// `08:00–09:30`; an end on a later day says so.
    pub times: String,
    /// Which column of its overlapping group the block takes, from 0.
    pub lane: u8,
    /// How many columns that group has.
    pub lanes: u8,
}

/// The blocks of `week`, one per entry that starts in it (the day an entry
/// starts on is the day it belongs to), by day and start. A running entry
/// ends at `now`.
pub fn week_blocks(
    entries: &[EntryView],
    week: IsoWeek,
    tz: &TimeZone,
    now: Timestamp,
) -> Vec<Block> {
    let monday = week.monday();
    let mut blocks: Vec<Block> = entries
        .iter()
        .filter_map(|v| block_of(v, monday, tz, now))
        .collect();
    blocks.sort_by_key(|b| (b.day, b.start_s, b.end_s, b.entry_id));
    assign_lanes(&mut blocks);
    blocks
}

fn block_of(v: &EntryView, monday: civil::Date, tz: &TimeZone, now: Timestamp) -> Option<Block> {
    let e = &v.entry;
    let start = e.start.to_zoned_datetime(tz.clone());
    let day = i64::from((start.date() - monday).get_days());
    let day = u8::try_from(day).ok().filter(|d| *d < 7)?;
    let start_s = wall_seconds(start.time());
    let start_slot = (start_s / SLOT_SECONDS) as u16;
    let end = e.end.unwrap_or(now).max(e.start);
    let end = end.to_zoned_datetime(tz.clone());
    let clipped = end.date() != start.date();
    // The wall clock can run backwards (the repeated hour of autumn) and a
    // very short entry fills no slot: every block gets at least one.
    let end_s = if clipped {
        DAY_SECONDS
    } else {
        wall_seconds(end.time())
    }
    .max(start_s + 1);
    let end_slot = ceil_slot(end_s).max(start_slot + 1).min(DAY_SLOTS);
    let (label, color) = match &v.project {
        Some(p) => (p.name.clone(), p.color.clone()),
        None => (String::new(), String::new()),
    };
    let times = {
        let from = period::fmt_hm(e.start, tz);
        match e.end {
            None => format!("{from}\u{2013}"),
            Some(end) if period::local_date(end, tz) != start.date() => {
                format!("{from}\u{2013}{} (+1)", period::fmt_hm(end, tz))
            }
            Some(end) => format!("{from}\u{2013}{}", period::fmt_hm(end, tz)),
        }
    };
    Some(Block {
        entry_id: e.id,
        day,
        start_slot,
        end_slot,
        start_s,
        end_s,
        label,
        color,
        review: e.status == Status::NeedsReview,
        clipped,
        description: e.description.clone(),
        running: e.end.is_none(),
        reason: e.review_reason,
        times,
        lane: 0,
        lanes: 1,
    })
}

/// Seconds since local midnight on the wall clock.
fn wall_seconds(t: civil::Time) -> i64 {
    i64::from(t.hour()) * 3600 + i64::from(t.minute()) * 60 + i64::from(t.second())
}

/// The slot an end of `seconds` after midnight reaches into, rounded up.
fn ceil_slot(seconds: i64) -> u16 {
    ((seconds + SLOT_SECONDS - 1) / SLOT_SECONDS) as u16
}

/// Puts blocks that overlap in a day side by side: within a group of
/// overlapping blocks, each takes the first free lane. `blocks` is sorted by
/// day and start.
fn assign_lanes(blocks: &mut [Block]) {
    let mut i = 0;
    while i < blocks.len() {
        let day = blocks[i].day;
        // One group: blocks of the day that chain by overlapping.
        let mut lane_ends: Vec<i64> = Vec::new();
        let mut group_end = 0;
        let first = i;
        while i < blocks.len()
            && blocks[i].day == day
            && (i == first || blocks[i].start_s < group_end)
        {
            let b = &mut blocks[i];
            let lane = lane_ends
                .iter()
                .position(|end| *end <= b.start_s)
                .unwrap_or(lane_ends.len());
            if lane == lane_ends.len() {
                lane_ends.push(b.end_s);
            } else {
                lane_ends[lane] = b.end_s;
            }
            b.lane = u8::try_from(lane).unwrap_or(u8::MAX);
            group_end = group_end.max(b.end_s);
            i += 1;
        }
        let lanes = u8::try_from(lane_ends.len()).unwrap_or(u8::MAX);
        for b in &mut blocks[first..i] {
            b.lanes = lanes.max(1);
        }
    }
}

/// The hours the grid shows: 06 to 22, or more when a block lies outside
/// them. The end is exclusive (24 shows the last hour of the day).
pub fn visible_hours(blocks: &[Block]) -> (u16, u16) {
    let first = blocks
        .iter()
        .map(|b| b.start_slot / 4)
        .min()
        .map_or(FIRST_HOUR, |h| h.min(FIRST_HOUR));
    let last = blocks
        .iter()
        .map(|b| b.end_slot.div_ceil(4))
        .max()
        .map_or(LAST_HOUR, |h| h.max(LAST_HOUR));
    (first, last)
}

/// One day of the month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthDay {
    pub date: civil::Date,
    /// All work the day's finished entries add up to, counted or not.
    pub work_s: i64,
    /// What an entry that runs and started on the day has so far (not in
    /// `work_s`: a running entry has no time yet, as in `load_range`).
    pub running_s: i64,
    /// The kind of absence on the day (sickness when there is both).
    pub absence: Option<AbsenceKind>,
    /// An entry or an absence on the day needs a look.
    pub review: bool,
    /// A public holiday in the organisation's calendar.
    pub holiday: bool,
    /// The absence in seconds, all kinds.
    pub absence_s: i64,
}

/// The days `from` to `to` (both included) with what happened on them.
pub fn month_days(
    entries: &[EntryView],
    absences: &[Absence],
    from: civil::Date,
    to: civil::Date,
    tz: &TimeZone,
    cal: HolidayCalendar,
) -> Vec<MonthDay> {
    let lines = finished_lines(entries, tz);
    let absence_lines: Vec<AbsenceLine> = absences.iter().map(Absence::line).collect();
    let mut review: HashMap<civil::Date, bool> = HashMap::new();
    for v in entries
        .iter()
        .filter(|v| v.entry.status == Status::NeedsReview)
    {
        review.insert(period::local_date(v.entry.start, tz), true);
    }
    for a in absences.iter().filter(|a| a.status == Status::NeedsReview) {
        review.insert(a.day, true);
    }
    let mut days = Vec::new();
    let mut d = from;
    while d <= to {
        let t = summary::totals(&lines, &absence_lines, &TargetPlan::none(), d, d, cal);
        let on_day = || absences.iter().filter(move |a| a.day == d);
        let absence = if on_day().any(|a| a.kind == AbsenceKind::Sickness) {
            Some(AbsenceKind::Sickness)
        } else {
            on_day().map(|a| a.kind).next()
        };
        days.push(MonthDay {
            date: d,
            work_s: t.counted_s + t.other_s,
            running_s: running_on(entries, d, tz),
            absence,
            review: review.contains_key(&d),
            holiday: period::is_holiday(cal, d),
            absence_s: t.holiday_s + t.sickness_s,
        });
        let Ok(next) = d.tomorrow() else { break };
        d = next;
    }
    days
}

/// The entries as work lines for `summary::totals`: the finished ones, each
/// on the day it starts on, as `summary::load_range` has them.
fn finished_lines(views: &[EntryView], tz: &TimeZone) -> Vec<WorkLine> {
    views
        .iter()
        .filter(|v| v.entry.end.is_some())
        .map(|v| WorkLine {
            date: period::local_date(v.entry.start, tz),
            project_id: v.entry.project_id,
            counts: v.project.as_ref().is_some_and(|p| p.counts_toward_target),
            seconds: v.net_s,
        })
        .collect()
}

/// What running entries that started on `d` have so far.
fn running_on(views: &[EntryView], d: civil::Date, tz: &TimeZone) -> i64 {
    views
        .iter()
        .filter(|v| v.entry.end.is_none() && period::local_date(v.entry.start, tz) == d)
        .map(|v| v.net_s)
        .sum()
}

// ---------------------------------------------------------------------------
// What the templates show
// ---------------------------------------------------------------------------

/// One block as the week template draws it.
pub struct BlockView {
    pub id: i64,
    pub href: String,
    pub label: String,
    pub description: String,
    pub color: String,
    pub times: String,
    pub start: u16,
    pub end: u16,
    pub lane: u8,
    pub lanes: u8,
    pub review: bool,
    /// The reason's stored name (`edited_by_other`); empty when none.
    pub reason_key: String,
    /// What the marker says; empty without a marker.
    pub marker: String,
    pub edited_by_other: bool,
    pub clipped: bool,
    pub running: bool,
    /// What the block says in words: project, times, description, marker. It
    /// is the block's accessible name and its tooltip (a narrow lane shows
    /// little text).
    pub title: String,
}

/// One column of the week grid.
pub struct DayColumn {
    pub date: String,
    pub weekday: String,
    pub day_number: u8,
    pub today: bool,
    pub holiday: bool,
    pub absences: Vec<AbsenceRow>,
    pub blocks: Vec<BlockView>,
    /// The new-entry link of every visible slot, top to bottom; empty for a
    /// viewer.
    pub slots: Vec<String>,
    /// The day's "add" link; empty for a viewer.
    pub add_href: String,
    pub add_label: String,
}

/// One day of the phone's list.
pub struct ListDay {
    pub label: String,
    pub total: String,
    pub rows: Vec<EntryRow>,
    pub absences: Vec<AbsenceRow>,
    pub add_href: String,
    pub holiday: bool,
}

/// One day in the month.
pub struct MonthCell {
    pub date: String,
    pub number: u8,
    pub in_month: bool,
    pub today: bool,
    pub holiday: bool,
    pub href: String,
    /// `7,50`, empty for no work.
    pub hours: String,
    /// `+1,50` for a running entry that started on the day, else empty.
    pub running: String,
    /// What `running` says in words.
    pub running_title: String,
    /// What the day's absence is called, empty for none.
    pub absence: String,
    pub sickness: bool,
    pub review: bool,
    /// What a screen reader hears for the day.
    pub summary: String,
}

/// One week of the month grid.
pub struct MonthWeek {
    pub number: i8,
    pub href: String,
    pub cells: Vec<MonthCell>,
}

#[derive(Template)]
#[template(path = "calendar_week.html")]
struct WeekPage {
    ctx: PageCtx,
    title: String,
    subtitle: String,
    prev_href: String,
    next_href: String,
    today_href: String,
    is_current: bool,
    month_href: String,
    week_href: String,
    columns: Vec<DayColumn>,
    /// The first slot shown (hour × 4) and how many are shown.
    base: u16,
    slots: u16,
    hours: Vec<String>,
    list: Vec<ListDay>,
    strip: WeekStrip,
    /// What running entries have so far (`+ 1,50 h running`); empty for none.
    running: String,
    can_edit: bool,
    add_href: String,
    other_name: String,
    picker: Option<Picker>,
    week_field: String,
}

#[derive(Template)]
#[template(path = "calendar_month.html")]
struct MonthPage {
    ctx: PageCtx,
    title: String,
    subtitle: String,
    prev_href: String,
    next_href: String,
    today_href: String,
    is_current: bool,
    month_href: String,
    week_href: String,
    weekdays: Vec<String>,
    weeks: Vec<MonthWeek>,
    strip: WeekStrip,
    /// What running entries have so far (`+ 1,50 h running`); empty for none.
    running: String,
    can_edit: bool,
    add_href: String,
    other_name: String,
    picker: Option<Picker>,
    month_field: String,
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

/// `YYYY-MM` as the first day of the month.
fn parse_month(s: &str) -> Option<civil::Date> {
    let (y, m) = s.trim().split_once('-')?;
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if y.len() != 4 || m.len() != 2 || !digits(y) || !digits(m) {
        return None;
    }
    civil::Date::new(y.parse().ok()?, m.parse().ok()?, 1).ok()
}

fn month_key(d: civil::Date) -> String {
    format!("{:04}-{:02}", d.year(), d.month())
}

/// The link to a neighbouring week; empty when the week is out of the years
/// the page can read (so the link is left out, not broken).
fn week_nav(week: IsoWeek, in_range: bool, user_q: &str) -> String {
    if in_range {
        week_href(week, user_q)
    } else {
        String::new()
    }
}

/// The link to `week`, or none when the week is outside the years 0 to 9999
/// (a month at the very end of the range has days in such weeks).
fn readable_week_href(week: IsoWeek, user_q: &str) -> String {
    week_nav(week, (0..=9999).contains(&week.year()), user_q)
}

/// `+ 1,50 h running` for the running entries of `views`; empty for none.
fn running_text(views: &[EntryView]) -> String {
    let mut running = views.iter().filter(|v| v.entry.end.is_none()).peekable();
    if running.peek().is_none() {
        return String::new();
    }
    let seconds: i64 = running.map(|v| v.net_s).sum();
    i18n::tf(
        "calendar.running_extra",
        &[("hours", &period::fmt_hours(seconds))],
    )
}

/// The entries that start on the days `from` to `to` (the grid has weeks
/// around the month; the month's sums are for the month alone).
fn views_in(
    views: &[EntryView],
    from: civil::Date,
    to: civil::Date,
    tz: &TimeZone,
) -> Vec<EntryView> {
    views
        .iter()
        .filter(|v| {
            let d = period::local_date(v.entry.start, tz);
            d >= from && d <= to
        })
        .cloned()
        .collect()
}

fn week_href(week: IsoWeek, user_q: &str) -> String {
    format!("/calendar?week={week}{user_q}")
}

fn month_href(first: civil::Date, user_q: &str) -> String {
    format!("/calendar?month={}{user_q}", month_key(first))
}

/// "December 2026" / "desember 2026".
fn month_title(first: civil::Date) -> String {
    let name = i18n::t("fmt.months_long")
        .split('|')
        .nth(usize::try_from(first.month() - 1).unwrap_or(0))
        .unwrap_or_default();
    let mut chars = name.chars();
    let name = match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect::<String>(),
        None => String::new(),
    };
    format!("{name} {}", first.year())
}

fn week_title(week: IsoWeek) -> String {
    i18n::tf(
        "entries.week_title",
        &[
            ("week", &week.week().to_string()),
            ("year", &week.year().to_string()),
        ],
    )
}

fn weekday_name(d: civil::Date) -> String {
    i18n::weekday_name(d.weekday().to_monday_one_offset(), false).to_string()
}

fn signed_hours(seconds: i64) -> String {
    let text = period::fmt_hours(seconds);
    if seconds > 0 && text != "0,00" {
        format!("+{text}")
    } else {
        text
    }
}

/// The sums of a period as the strip above the calendar shows them.
fn strip_of(title: String, href: String, t: &Totals) -> WeekStrip {
    let (target, deviation, deviation_class) = match (t.target_s, t.deviation_s) {
        (Some(target), Some(dev)) => (
            period::fmt_hours(target),
            signed_hours(dev),
            if dev >= 0 { "text-ok" } else { "text-bad" },
        ),
        _ => (String::new(), String::new(), ""),
    };
    WeekStrip {
        title,
        href,
        total: period::fmt_hours(t.counted_s + t.other_s + t.holiday_s + t.sickness_s),
        counted: period::fmt_hours(t.sum_s()),
        target,
        deviation,
        deviation_class,
    }
}

fn kind_label(k: AbsenceKind) -> &'static str {
    match k {
        AbsenceKind::Holiday => i18n::t("absences.kind_holiday"),
        AbsenceKind::Sickness => i18n::t("absences.kind_sickness"),
    }
}

/// `2026-12-08T10:15`: the local time of slot `slot` on `date`.
fn slot_time(date: civil::Date, slot: u16) -> String {
    format!("{date}T{:02}:{:02}", slot / 4, (slot % 4) * 15)
}

async fn load_org(core: &Core) -> ApiResult<Org> {
    core.with_conn(|c| org::org(c, org::ORG_ID)).await
}

async fn shown_person(
    core: &Core,
    user: &CurrentUser,
    org: &Org,
    asked: Option<String>,
) -> ApiResult<Shown> {
    let (viewer, org) = (user.clone(), org.clone());
    core.with_conn(move |c| access::shown(c, &viewer, &org, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<(SignedCookieJar, Response)> {
    let now = puffin.clock.now();
    let org = load_org(&core).await?;
    let shown = shown_person(&core, &user, &org, query_value(&uri, "user")).await?;
    let tz = period::tz_of(&org);
    let today = period::local_date(now, &tz);
    let view = View {
        core: &core,
        user: &user,
        jar,
        org: &org,
        shown,
        tz,
        now,
        today,
    };
    match query_value(&uri, "month") {
        Some(m) => {
            let first = parse_month(&m).unwrap_or(today.first_of_month());
            view.month(first).await
        }
        None => {
            let week = query_value(&uri, "week")
                .and_then(|w| IsoWeek::parse(&w))
                .unwrap_or_else(|| period::iso_week(today));
            view.week(week).await
        }
    }
}

/// What both views share.
struct View<'a> {
    core: &'a Core,
    user: &'a CurrentUser,
    jar: SignedCookieJar,
    org: &'a Org,
    shown: Shown,
    tz: TimeZone,
    now: Timestamp,
    today: civil::Date,
}

impl View<'_> {
    /// The person's entries starting from the start of `from` to the end of
    /// `to`, their absence on those days and their target.
    async fn load(
        &self,
        from: civil::Date,
        to: civil::Date,
    ) -> ApiResult<(Vec<EntryView>, Vec<Absence>, TargetPlan)> {
        let (uid, now) = (self.shown.user_id, self.now);
        let (start, _) = period::day_bounds(from, &self.tz);
        let (_, end) = period::day_bounds(to, &self.tz);
        self.core
            .with_conn(move |c| {
                org::ensure_member(c, uid)?;
                let target = org::target_plan(c, uid)?;
                let views = list_range(c, ORG_ID, uid, start, end, now)?;
                let absent = absences::list_range(c, ORG_ID, uid, from, to)?;
                Ok((views, absent, target))
            })
            .await
    }

    fn user_q(&self) -> String {
        self.shown.query('&')
    }

    fn add_href(&self) -> String {
        if self.user.can_edit() {
            format!("/entries/new{}", self.shown.query('?'))
        } else {
            String::new()
        }
    }

    async fn week(self, week: IsoWeek) -> ApiResult<(SignedCookieJar, Response)> {
        let user_q = self.user_q();
        let days = week.days();
        let (monday, sunday) = (days[0], days[6]);
        let (views, absent, target) = self.load(monday, sunday).await?;
        let ids: Vec<i64> = views.iter().map(|v| v.entry.id).collect();
        let tag_map = self
            .core
            .with_conn(move |c| tags::for_entries(c, ids))
            .await?;
        let cal = self.org.holiday_calendar;
        let can_edit = self.user.can_edit();
        let blocks = week_blocks(&views, week, &self.tz, self.now);
        let (first_hour, last_hour) = visible_hours(&blocks);
        let (base, end) = (first_hour * 4, last_hour * 4);
        let lines = finished_lines(&views, &self.tz);
        let absence_lines: Vec<AbsenceLine> = absent.iter().map(Absence::line).collect();
        let totals = summary::totals(&lines, &absence_lines, &target, monday, sunday, cal);
        let running = running_text(&views);

        let mut by_day: HashMap<u8, Vec<BlockView>> = HashMap::new();
        for b in &blocks {
            by_day.entry(b.day).or_default().push(block_view(b));
        }
        let mut rows: HashMap<civil::Date, Vec<EntryRow>> = HashMap::new();
        for v in &views {
            rows.entry(period::local_date(v.entry.start, &self.tz))
                .or_default()
                .push(row_of(v, &self.tz, &tag_map));
        }
        let mut columns = Vec::new();
        let mut list = Vec::new();
        for (i, &d) in days.iter().enumerate() {
            let add_href = if can_edit {
                format!("/entries/new?start={d}{user_q}")
            } else {
                String::new()
            };
            columns.push(DayColumn {
                date: d.to_string(),
                weekday: weekday_name(d),
                day_number: u8::try_from(d.day()).unwrap_or(1),
                today: d == self.today,
                holiday: period::is_holiday(cal, d),
                absences: absences_of(&absent, d),
                blocks: by_day.remove(&(i as u8)).unwrap_or_default(),
                slots: if can_edit {
                    (base..end)
                        .map(|s| format!("/entries/new?start={}{user_q}", slot_time(d, s)))
                        .collect()
                } else {
                    Vec::new()
                },
                add_label: i18n::tf(
                    "entries.add_on",
                    &[("day", &i18n::fmt_weekday_day_month_in(i18n::current(), d))],
                ),
                add_href: add_href.clone(),
            });
            let day_totals =
                summary::totals(&lines, &absence_lines, &TargetPlan::none(), d, d, cal);
            list.push(ListDay {
                label: i18n::fmt_weekday_day_month_in(i18n::current(), d),
                total: period::fmt_hours(
                    day_totals.counted_s
                        + day_totals.other_s
                        + day_totals.holiday_s
                        + day_totals.sickness_s,
                ),
                rows: rows.remove(&d).unwrap_or_default(),
                absences: absences_of(&absent, d),
                add_href,
                holiday: period::is_holiday(cal, d),
            });
        }
        let this_week = period::iso_week(self.today);
        let month_for_toggle = days[3].first_of_month();
        let title = week_title(week);
        let (ctx, jar) = PageCtx::build(
            self.core,
            Some(self.user),
            &self.jar,
            title.clone(),
            "calendar",
            "",
        )
        .await;
        let hours = (first_hour..last_hour)
            .map(|h| format!("{h:02}:00"))
            .collect();
        let page = WeekPage {
            ctx,
            subtitle: i18n::t(if can_edit {
                "calendar.sub_week"
            } else {
                "calendar.sub_week_read"
            })
            .to_string(),
            prev_href: week_nav(week.prev(), week.prev().year() >= 0, &user_q),
            next_href: week_nav(week.next(), week.next().year() <= 9999, &user_q),
            today_href: week_href(this_week, &user_q),
            is_current: week == this_week,
            month_href: month_href(month_for_toggle, &user_q),
            week_href: week_href(week, &user_q),
            columns,
            base,
            slots: end - base,
            hours,
            list,
            strip: strip_of(title.clone(), week_href(week, &user_q), &totals),
            running,
            can_edit,
            add_href: self.add_href(),
            other_name: self.shown.other_name.clone(),
            picker: self.shown.picker,
            week_field: week.to_string(),
            title,
        };
        Ok((jar, HtmlTemplate(page).into_response()))
    }

    async fn month(self, first: civil::Date) -> ApiResult<(SignedCookieJar, Response)> {
        let user_q = self.user_q();
        let last = first.last_of_month();
        // Whole weeks: the days around the month show what happened on them
        // too, dimmed.
        let grid_from = period::iso_week(first).monday();
        let grid_to = period::iso_week(last).days()[6];
        let (views, absent, target) = self.load(grid_from, grid_to).await?;
        let cal = self.org.holiday_calendar;
        let days = month_days(&views, &absent, grid_from, grid_to, &self.tz, cal);
        let lines = finished_lines(&views, &self.tz);
        let absence_lines: Vec<AbsenceLine> = absent.iter().map(Absence::line).collect();
        let totals = summary::totals(&lines, &absence_lines, &target, first, last, cal);
        let running = running_text(&views_in(&views, first, last, &self.tz));

        let cells: Vec<MonthCell> = days
            .iter()
            .map(|m| {
                let absence = m.absence.map(kind_label).unwrap_or_default().to_string();
                let hours = if m.work_s > 0 {
                    period::fmt_hours(m.work_s)
                } else {
                    String::new()
                };
                let mut said = vec![i18n::fmt_weekday_day_month_in(i18n::current(), m.date)];
                if m.holiday {
                    said.push(i18n::t("entries.holiday").to_string());
                }
                if !hours.is_empty() {
                    said.push(i18n::tf("entries.logged", &[("hours", &hours)]));
                }
                let (running, running_title) = if m.running_s > 0 {
                    let h = period::fmt_hours(m.running_s);
                    (
                        format!("+{h}"),
                        i18n::tf("calendar.running_extra", &[("hours", &h)]),
                    )
                } else {
                    (String::new(), String::new())
                };
                if !running_title.is_empty() {
                    said.push(running_title.clone());
                }
                if !absence.is_empty() {
                    said.push(absence.clone());
                }
                if m.review {
                    said.push(i18n::t("calendar.needs_look").to_string());
                }
                MonthCell {
                    date: m.date.to_string(),
                    number: u8::try_from(m.date.day()).unwrap_or(1),
                    in_month: m.date >= first && m.date <= last,
                    today: m.date == self.today,
                    holiday: m.holiday,
                    href: readable_week_href(period::iso_week(m.date), &user_q),
                    hours,
                    running,
                    running_title,
                    sickness: m.absence == Some(AbsenceKind::Sickness),
                    absence,
                    review: m.review,
                    summary: said.join(", "),
                }
            })
            .collect();
        let mut weeks = Vec::new();
        let mut rest = cells;
        while !rest.is_empty() {
            let tail = rest.split_off(7.min(rest.len()));
            let week = period::iso_week(rest[0].date.parse::<civil::Date>().unwrap_or(first));
            weeks.push(MonthWeek {
                number: week.week(),
                href: readable_week_href(week, &user_q),
                cells: rest,
            });
            rest = tail;
        }
        let this_month = self.today.first_of_month();
        let prev = first.checked_sub(1.month()).ok().filter(|d| d.year() >= 0);
        let next = first
            .checked_add(1.month())
            .ok()
            .filter(|d| d.year() <= 9999);
        let week_for_toggle = if first == this_month {
            period::iso_week(self.today)
        } else {
            // The week of the 4th: the first week that is mostly in the month.
            period::iso_week(first.checked_add(3.days()).unwrap_or(first))
        };
        let title = month_title(first);
        let (ctx, jar) = PageCtx::build(
            self.core,
            Some(self.user),
            &self.jar,
            title.clone(),
            "calendar",
            "",
        )
        .await;
        let page = MonthPage {
            ctx,
            subtitle: i18n::t("calendar.sub_month").to_string(),
            prev_href: prev.map(|d| month_href(d, &user_q)).unwrap_or_default(),
            next_href: next.map(|d| month_href(d, &user_q)).unwrap_or_default(),
            today_href: month_href(this_month, &user_q),
            is_current: first == this_month,
            month_href: month_href(first, &user_q),
            week_href: readable_week_href(week_for_toggle, &user_q),
            weekdays: weeks
                .first()
                .map(|w| {
                    w.cells
                        .iter()
                        .filter_map(|c| c.date.parse::<civil::Date>().ok())
                        .map(weekday_name)
                        .collect()
                })
                .unwrap_or_default(),
            weeks,
            strip: strip_of(title.clone(), month_href(first, &user_q), &totals),
            running,
            can_edit: self.user.can_edit(),
            add_href: self.add_href(),
            other_name: self.shown.other_name.clone(),
            picker: self.shown.picker,
            month_field: month_key(first),
            title,
        };
        Ok((jar, HtmlTemplate(page).into_response()))
    }
}

fn absences_of(all: &[Absence], d: civil::Date) -> Vec<AbsenceRow> {
    all.iter()
        .filter(|a| a.day == d)
        .map(absences::row_of)
        .collect()
}

fn block_view(b: &Block) -> BlockView {
    let marker = match (b.review, b.reason) {
        (true, Some(r)) => review::reason_label(r).to_string(),
        (true, None) => i18n::t("entries.needs_review").to_string(),
        _ => String::new(),
    };
    let name = if b.label.is_empty() {
        i18n::t("entries.no_project")
    } else {
        &b.label
    };
    let mut title = format!("{name}, {}", b.times);
    for part in [&b.description, &marker] {
        if !part.is_empty() {
            title.push_str(", ");
            title.push_str(part);
        }
    }
    if b.clipped {
        title.push_str(", ");
        title.push_str(i18n::t("calendar.continues"));
    }
    BlockView {
        title,
        id: b.entry_id,
        href: format!("/entries/{}", b.entry_id),
        label: b.label.clone(),
        description: b.description.clone(),
        color: b.color.clone(),
        times: b.times.clone(),
        start: b.start_slot,
        end: b.end_slot,
        lane: b.lane,
        lanes: b.lanes,
        review: b.review,
        reason_key: b.reason.map(|r| r.as_str().to_string()).unwrap_or_default(),
        marker,
        edited_by_other: b.reason == Some(ReviewReason::EditedByOther),
        clipped: b.clipped,
        running: b.running,
    }
}
