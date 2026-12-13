//! The pages for time: Today (the running timer, quick start, the day's
//! entries and the week so far), the week list, the entry form with its
//! breaks, and the timer buttons.
//!
//! A person sees and changes their own entries; an administrator who may see
//! everyone's time picks the person with `?user=<id>` (`crate::access`), and
//! what they change is marked for the person to approve (`crate::review`).
//! Another person's entry is otherwise "not found", never "forbidden".

use std::collections::HashMap;

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, civil};
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, flash};
use vole_kit::state::Core;

use super::breaks::{self, Break};
use super::timer;
use super::{
    Entry, EntryError, EntryInput, EntryView, MAX_ENTRY_SECONDS, list_range, net_of, running,
    tag_ids,
};
use crate::Puffin;
use crate::absences::{self, Absence, AbsenceRow, VacationView};
use crate::access::{self, Mode, Picker, Shown, Want};
use crate::audit::Actor;
use crate::db::{ReviewReason, Source, Status, write};
use crate::org;
use crate::period::{self, BreakError, BreakSpan, IsoWeek, TargetPlan};
use crate::projects::{self, Project};
use crate::scope::OrgScope;
use crate::summary::{self, AbsenceLine, Totals, WorkLine};
use crate::tags::{self, Tag};

/// The routes of the time pages and the timer buttons.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/", on_get(today))
        .route("/entries", on_get(week_page))
        .route("/entries/new", on_get(new_page).post(create))
        .route("/entries/{id}", on_get(edit_page).post(save))
        .route("/entries/{id}/delete", post(delete_entry))
        .route("/entries/{id}/breaks", post(add_break))
        .route("/entries/{id}/breaks/{bid}/delete", post(delete_break))
        .route("/timer/start", post(timer_start))
        .route("/timer/stop", post(timer_stop))
        .route("/timer/break", post(timer_break))
}

// ---------------------------------------------------------------------------
// What the templates show
// ---------------------------------------------------------------------------

/// One entry in a list.
pub struct EntryRow {
    pub href: String,
    /// The project's name, or "No project".
    pub project: String,
    /// The project's colour; empty without a project.
    pub color: String,
    pub description: String,
    /// `08:00–16:00`; a running entry has no end, and an end on a later day
    /// says so.
    pub times: String,
    /// Net hours, `7,50`.
    pub net: String,
    pub running: bool,
    /// Why the entry needs a look; empty when it does not.
    pub review: String,
    /// Where an automatic entry came from; empty for manual and timer ones.
    pub source: String,
    /// The names of the entry's tags.
    pub tags: Vec<String>,
}

/// The week's sums: worked, target and deviation.
pub struct WeekStrip {
    pub title: String,
    pub href: String,
    /// Everything logged: all work, holiday and sickness.
    pub total: String,
    /// What is measured against the target: counted work, holiday and
    /// sickness.
    pub counted: String,
    /// Empty when the person has no weekly target.
    pub target: String,
    pub deviation: String,
    /// `text-ok` (on or above target) or `text-bad` (below).
    pub deviation_class: &'static str,
}

/// The running entry on Today.
pub struct RunningCard {
    pub href: String,
    pub project: String,
    pub color: String,
    pub description: String,
    pub since: String,
    pub elapsed: String,
    pub on_break: bool,
}

/// One day of the week list.
pub struct DayGroup {
    pub label: String,
    /// Everything logged on the day: work and absence.
    pub total: String,
    pub rows: Vec<EntryRow>,
    pub absences: Vec<AbsenceRow>,
    pub add_href: String,
    pub holiday: bool,
}

/// One project in a picker.
pub struct ProjectChoice {
    pub id: i64,
    pub name: String,
    pub selected: bool,
}

/// One tag in the entry form.
pub struct TagChoice {
    pub id: i64,
    pub name: String,
    pub checked: bool,
}

/// One option of a filter on the week list.
pub struct FilterChoice {
    pub id: i64,
    pub name: String,
    pub selected: bool,
}

/// The filters of the week list: what the person picked, and what they can
/// pick from.
pub struct WeekFilter {
    pub projects: Vec<FilterChoice>,
    pub clients: Vec<FilterChoice>,
    pub tags: Vec<FilterChoice>,
    /// Whether the list is filtered.
    pub active: bool,
}

impl WeekFilter {
    /// Whether there is anything to filter on.
    pub fn any(&self) -> bool {
        !(self.projects.is_empty() && self.clients.is_empty() && self.tags.is_empty())
    }
}

/// The add or edit form (`id` 0: add). The fields hold what was typed.
pub struct EntryForm {
    pub id: i64,
    pub date: String,
    pub start: String,
    pub end_date: String,
    pub end: String,
    pub duration: String,
    pub project_id: Option<i64>,
    pub description: String,
    /// The tags ticked in the form; only meaningful when `tags_posted`.
    pub tag_ids: Vec<i64>,
    /// The form listed the tags (a person with no tags to pick from sends
    /// nothing): without this the entry keeps the tags it has.
    pub tags_posted: bool,
    /// What is wrong; shown above the form.
    pub error: String,
    /// The entry runs: the end may stay empty.
    pub running: bool,
}

impl EntryForm {
    pub fn action(&self) -> String {
        if self.id == 0 {
            "/entries/new".into()
        } else {
            format!("/entries/{}", self.id)
        }
    }
}

/// What the edit page shows about a saved entry.
pub struct EntryInfo {
    pub source: String,
    pub review: String,
    pub locked: bool,
    pub net: String,
    pub delete_action: String,
    pub breaks_action: String,
}

/// One break on the edit page.
pub struct BreakRow {
    pub label: String,
    pub delete_action: String,
}

/// The add-break form.
#[derive(Default)]
pub struct BreakForm {
    pub start: String,
    pub end: String,
    pub minutes: String,
    pub error: String,
}

#[derive(Template)]
#[template(path = "today.html")]
struct TodayPage {
    ctx: PageCtx,
    date_label: String,
    running: Option<RunningCard>,
    pinned: Vec<Project>,
    projects: Vec<ProjectChoice>,
    rows: Vec<EntryRow>,
    absences: Vec<AbsenceRow>,
    day_total: String,
    strip: WeekStrip,
    add_href: String,
    vacation: VacationView,
    /// Not a viewer.
    can_edit: bool,
    /// The person's id when it is not the viewer (hidden fields), else empty.
    user_field: String,
    /// The person's name when it is not the viewer.
    other_name: String,
    picker: Option<Picker>,
    /// `?user=<id>` for links that stay on the person's pages, else empty.
    user_q: String,
}

#[derive(Template)]
#[template(path = "entries_week.html")]
struct WeekPage {
    ctx: PageCtx,
    title: String,
    prev_href: String,
    next_href: String,
    this_week_href: String,
    is_this_week: bool,
    days: Vec<DayGroup>,
    strip: WeekStrip,
    add_href: String,
    /// The week shown (the picker keeps it).
    week_field: String,
    can_edit: bool,
    other_name: String,
    picker: Option<Picker>,
    filters: WeekFilter,
    /// A filter is set and no entry of the week passes it.
    none_match: bool,
    /// The person shown, as a hidden field for the filter form (empty for
    /// the viewer's own).
    user_field: String,
    clear_href: String,
}

#[derive(Template)]
#[template(path = "entry_edit.html")]
struct EditPage {
    ctx: PageCtx,
    title: String,
    back_href: String,
    form: EntryForm,
    projects: Vec<ProjectChoice>,
    tags: Vec<TagChoice>,
    info: Option<EntryInfo>,
    breaks: Vec<BreakRow>,
    break_form: BreakForm,
    can_edit: bool,
    /// Only the person deletes their entry.
    can_delete: bool,
    /// The person's id on a new entry for someone else (a hidden field).
    user_field: String,
    /// The person's name when it is not the viewer.
    other_name: String,
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

fn review_label(r: ReviewReason) -> &'static str {
    match r {
        ReviewReason::AutoClosed => i18n::t("entries.reason_auto_closed"),
        ReviewReason::StoppedByOther => i18n::t("entries.reason_stopped_by_other"),
        ReviewReason::LateEvent => i18n::t("entries.reason_late_event"),
        ReviewReason::EditedByOther => i18n::t("entries.reason_edited_by_other"),
        ReviewReason::WorkoutChanged => i18n::t("entries.reason_workout_changed"),
        ReviewReason::PossibleDuplicate => i18n::t("entries.reason_possible_duplicate"),
    }
}

fn source_label(s: Source) -> &'static str {
    match s {
        Source::Manual | Source::Timer => "",
        Source::Zone => i18n::t("entries.source_zone"),
        Source::Workout => i18n::t("entries.source_workout"),
        Source::Import => i18n::t("entries.source_import"),
    }
}

fn review_of(e: &Entry) -> String {
    match (e.status, e.review_reason) {
        (Status::NeedsReview, Some(r)) => review_label(r).to_string(),
        (Status::NeedsReview, None) => i18n::t("entries.needs_review").to_string(),
        (Status::Ok, _) => String::new(),
    }
}

fn times_of(e: &Entry, tz: &TimeZone) -> String {
    let start = period::fmt_hm(e.start, tz);
    match e.end {
        None => format!("{start}\u{2013}"),
        // An entry is at most 24 hours, so it ends on its own day or the next.
        Some(end) if period::local_date(end, tz) != period::local_date(e.start, tz) => {
            format!("{start}\u{2013}{} (+1)", period::fmt_hm(end, tz))
        }
        Some(end) => format!("{start}\u{2013}{}", period::fmt_hm(end, tz)),
    }
}

fn project_label(p: Option<&Project>) -> (String, String) {
    match p {
        Some(p) => (p.name.clone(), p.color.clone()),
        None => (i18n::t("entries.no_project").to_string(), String::new()),
    }
}

pub(crate) fn row_of(v: &EntryView, tz: &TimeZone, tags: &HashMap<i64, Vec<Tag>>) -> EntryRow {
    let (project, color) = project_label(v.project.as_ref());
    EntryRow {
        href: format!("/entries/{}", v.entry.id),
        project,
        color,
        description: v.entry.description.clone(),
        times: times_of(&v.entry, tz),
        net: period::fmt_hours(v.net_s),
        running: v.entry.end.is_none(),
        review: review_of(&v.entry),
        source: source_label(v.entry.source).to_string(),
        tags: tags
            .get(&v.entry.id)
            .map(|t| t.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default(),
    }
}

/// The entries as work lines for `summary::totals` (the day an entry starts
/// on is the day it belongs to).
fn work_lines(views: &[EntryView], tz: &TimeZone) -> Vec<WorkLine> {
    views
        .iter()
        .map(|v| WorkLine {
            date: period::local_date(v.entry.start, tz),
            project_id: v.entry.project_id,
            counts: v.project.as_ref().is_some_and(|p| p.counts_toward_target),
            seconds: v.net_s,
        })
        .collect()
}

/// All work on the days `from` to `to`, counted or not.
fn worked_s(t: &Totals) -> i64 {
    t.counted_s + t.other_s
}

/// Everything logged: all work, holiday and sickness.
fn logged_s(t: &Totals) -> i64 {
    worked_s(t) + t.holiday_s + t.sickness_s
}

fn signed_hours(seconds: i64) -> String {
    let text = period::fmt_hours(seconds);
    if seconds > 0 && text != "0,00" {
        format!("+{text}")
    } else {
        text
    }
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

/// The week list of `week`; `user_q` (`&user=<id>`) keeps another person's.
fn week_href(week: IsoWeek, user_q: &str) -> String {
    format!("/entries?week={week}{user_q}")
}

fn strip_of(week: IsoWeek, t: &Totals, user_q: &str) -> WeekStrip {
    let (target, deviation, deviation_class) = match (t.target_s, t.deviation_s) {
        (Some(target), Some(dev)) => (
            period::fmt_hours(target),
            signed_hours(dev),
            if dev >= 0 { "text-ok" } else { "text-bad" },
        ),
        _ => (String::new(), String::new(), ""),
    };
    WeekStrip {
        title: week_title(week),
        href: week_href(week, user_q),
        total: period::fmt_hours(logged_s(t)),
        counted: period::fmt_hours(t.sum_s()),
        target,
        deviation,
        deviation_class,
    }
}

/// The week's limits as UTC times: Monday's start to the next Monday's.
fn week_bounds(week: IsoWeek, tz: &TimeZone) -> (Timestamp, Timestamp) {
    let days = week.days();
    (
        period::day_bounds(days[0], tz).0,
        period::day_bounds(days[6], tz).1,
    )
}

fn day_label(d: civil::Date) -> String {
    i18n::fmt_weekday_day_month_in(i18n::current(), d)
}

fn choices(
    projects: &[Project],
    selected: Option<i64>,
    clients: &HashMap<i64, String>,
) -> Vec<ProjectChoice> {
    projects
        .iter()
        .map(|p| ProjectChoice {
            id: p.id,
            name: crate::clients::project_label(&p.name, p.client_id, clients),
            selected: selected == Some(p.id),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Reading forms
// ---------------------------------------------------------------------------

/// The last value sent for `key`.
fn form_value(body: &[u8], key: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    form_value(uri.query().unwrap_or("").as_bytes(), key)
}

/// A project id that no project has: what a `project_id` that is not a
/// number reads as, so that the model answers "no such project".
const NO_SUCH_PROJECT: i64 = -1;

fn project_field(body: &[u8]) -> Option<i64> {
    match form_value(body, "project_id") {
        Some(raw) if !raw.trim().is_empty() => Some(raw.trim().parse().unwrap_or(NO_SUCH_PROJECT)),
        _ => None,
    }
}

/// A tag id that no tag has: what a `tag_id` that is not a number reads as,
/// so that the model answers "no such tag".
const NO_SUCH_TAG: i64 = -1;

/// The tags ticked in the form.
fn tag_field(body: &[u8]) -> Vec<i64> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == "tag_id")
        .map(|(_, v)| v.trim().parse().unwrap_or(NO_SUCH_TAG))
        .collect()
}

/// A duration in seconds: `7:30` (hours and minutes) or `7,5` / `7.5` / `7`
/// (hours, at most two decimals). `None` for anything else.
pub(crate) fn parse_duration(s: &str) -> Option<i64> {
    let s = s.trim();
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if let Some((h, m)) = s.split_once(':') {
        if !digits(h) || h.len() > 3 || m.len() != 2 || !digits(m) {
            return None;
        }
        let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
        return (m < 60).then_some(h * 3600 + m * 60);
    }
    let (h, frac) = match s.split_once([',', '.']) {
        Some((h, f)) if digits(f) => (h, f),
        Some(_) => return None,
        None => (s, ""),
    };
    if !digits(h) || h.len() > 3 || frac.len() > 2 {
        return None;
    }
    let hours: i64 = h.parse().ok()?;
    let frac_s = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 360,
        _ => frac.parse::<i64>().ok()? * 36,
    };
    Some(hours * 3600 + frac_s)
}

fn read_form(body: &[u8], base: EntryForm) -> EntryForm {
    let field = |key: &str| form_value(body, key).unwrap_or_default().trim().to_string();
    EntryForm {
        date: field("date"),
        start: field("start"),
        end_date: field("end_date"),
        end: field("end"),
        duration: field("duration"),
        project_id: project_field(body),
        description: form_value(body, "description").unwrap_or_default(),
        tags_posted: form_value(body, "tags").is_some(),
        tag_ids: tag_field(body),
        error: String::new(),
        ..base
    }
}

/// The start and end the form says, or the catalog key of what is wrong. A
/// duration, when given, sets the end; without one the end time is on the end
/// date (the start date when empty). Only a running entry may leave both out.
fn form_times(
    form: &EntryForm,
    tz: &TimeZone,
) -> Result<(Timestamp, Option<Timestamp>), &'static str> {
    let start = period::parse_local(&form.date, &form.start, tz).map_err(|e| match e {
        period::PeriodError::InvalidDate => "entries.err_date",
        _ => "entries.err_start",
    })?;
    if !form.duration.is_empty() {
        let secs = parse_duration(&form.duration).ok_or("entries.err_duration")?;
        if secs > MAX_ENTRY_SECONDS {
            return Err("entries.err_too_long");
        }
        let end = start
            .checked_add(SignedDuration::from_secs(secs))
            .map_err(|_| "entries.err_duration")?;
        return Ok((start, Some(end)));
    }
    if !form.end.is_empty() {
        let date = if form.end_date.is_empty() {
            &form.date
        } else {
            &form.end_date
        };
        let end = period::parse_local(date, &form.end, tz).map_err(|e| match e {
            period::PeriodError::InvalidDate => "entries.err_end_date",
            _ => "entries.err_end",
        })?;
        return Ok((start, Some(end)));
    }
    if form.running {
        Ok((start, None))
    } else {
        Err("entries.err_end_missing")
    }
}

/// The catalog key of a mistake the person can fix; `None` for the rest.
fn error_key(e: &EntryError) -> Option<&'static str> {
    Some(match e {
        EntryError::EndBeforeStart => "entries.err_end_before_start",
        EntryError::TooLong => "entries.err_too_long",
        EntryError::AlreadyRunning => "entries.err_already_running",
        EntryError::UnknownProject => "entries.err_project",
        EntryError::UnknownTag => "entries.err_tag",
        EntryError::DescriptionTooLong => "entries.err_description_long",
        EntryError::StartInFuture => "entries.err_start_future",
        EntryError::NotRunning => "timer.err_not_running",
        EntryError::JustStarted => "timer.err_just_started",
        EntryError::EndInFuture => "entries.err_end_future",
        EntryError::Break(BreakError::Outside) => "breaks.err_outside",
        EntryError::Break(BreakError::Overlap) => "breaks.err_overlap",
        EntryError::Break(BreakError::ExceedsEntry) => "breaks.err_exceeds",
        EntryError::Break(BreakError::Invalid) => "breaks.err_invalid",
        EntryError::NotFound | EntryError::Forbidden | EntryError::Db(_) => return None,
    })
}

/// Turns a model error that is not the person's to fix into the page error.
fn fatal(e: EntryError) -> ApiError {
    match e {
        EntryError::NotFound | EntryError::Forbidden => ApiError::NotFound,
        other => ApiError::internal(other),
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// The entry `id` and whose it is, if the user may do `want` with it; else
/// "not found" (or "forbidden" for a change by a viewer).
async fn load_entry(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    id: i64,
    want: Want,
) -> ApiResult<(Entry, Mode)> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| {
        Ok(match super::get(c, scope.id(), id)? {
            Some(entry) => {
                access::check(c, &viewer, &scope, entry.user_id, want).map(|m| (entry, m))
            }
            None => Err(ApiError::NotFound),
        })
    })
    .await?
}

/// The person whose time is shown: `asked` (`?user=` or the form's `user`)
/// when the user may see them, else "not found"; the user without it.
async fn shown_person(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    asked: Option<String>,
) -> ApiResult<Shown> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| access::shown(c, &viewer, &scope, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

/// [`shown_person`] for a form post: in another organisation the person must
/// be named.
async fn shown_person_for_write(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    asked: Option<String>,
) -> ApiResult<Shown> {
    let (viewer, scope) = (user.clone(), scope.clone());
    core.with_conn(move |c| access::shown_for_write(c, &viewer, &scope, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

/// The person's id as a hidden form field when it is not the user.
fn user_field(shown: &Shown) -> String {
    if shown.is_other() {
        shown.user_id.to_string()
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Today
// ---------------------------------------------------------------------------

async fn today(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<TodayPage>)> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let shown = shown_person(&core, &user, &scope, query_value(&uri, "user")).await?;
    let uid = shown.user_id;
    let user_q = shown.query('&');
    let tz = period::tz_of(&scope.org);
    let today = period::local_date(now, &tz);
    let week = period::iso_week(today);
    let (from, to) = week_bounds(week, &tz);
    let (monday, sunday) = (week.days()[0], week.days()[6]);
    let (views, run, pinned, all, target, absent, vacation, tag_map, client_names) = core
        .with_conn(move |c| {
            org::ensure_member(c, uid)?;
            let target = org::target_plan(c, uid)?;
            let views = list_range(c, oid, uid, from, to, now)?;
            let tag_map = tags::for_entries(c, views.iter().map(|v| v.entry.id))?;
            let absent = absences::list_range(c, oid, uid, monday, sunday)?;
            let vacation = absences::load_vacation(c, oid, uid, today.year())?;
            let run = match running(c, oid, uid)? {
                Some(e) => {
                    let breaks = breaks::breaks_for(c, oid, e.id)?;
                    let project = match e.project_id {
                        Some(p) => projects::get(c, oid, p)?,
                        None => None,
                    };
                    Some((e, breaks, project))
                }
                None => None,
            };
            let pinned = projects::pinned(c, oid, uid)?;
            let all = projects::list(c, oid, false)?;
            let client_names = crate::clients::names(c, oid)?;
            Ok((
                views,
                run,
                pinned,
                all,
                target,
                absent,
                vacation,
                tag_map,
                client_names,
            ))
        })
        .await?;
    let lines = work_lines(&views, &tz);
    let absence_lines: Vec<AbsenceLine> = absent.iter().map(Absence::line).collect();
    let cal = scope.org.holiday_calendar;
    let week_totals = summary::totals(&lines, &absence_lines, &target, monday, sunday, cal);
    let day_totals = summary::totals(
        &lines,
        &absence_lines,
        &TargetPlan::none(),
        today,
        today,
        cal,
    );
    let rows = views
        .iter()
        .filter(|v| period::local_date(v.entry.start, &tz) == today)
        .map(|v| row_of(v, &tz, &tag_map))
        .collect();
    let absence_rows = absent
        .iter()
        .filter(|a| a.day == today)
        .map(absences::row_of)
        .collect();
    let running = run.map(|(e, breaks, project)| {
        let (project, color) = project_label(project.as_ref());
        RunningCard {
            href: format!("/entries/{}", e.id),
            project,
            color,
            description: e.description.clone(),
            since: period::fmt_hm(e.start, &tz),
            elapsed: period::fmt_hours(net_of(&e, &breaks, now)),
            on_break: breaks.iter().any(Break::is_open),
        }
    });
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("today.title"),
        "today",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(TodayPage {
            ctx,
            date_label: day_label(today),
            running,
            pinned,
            projects: choices(&all, None, &client_names),
            rows,
            absences: absence_rows,
            day_total: period::fmt_hours(logged_s(&day_totals)),
            strip: strip_of(week, &week_totals, &user_q),
            add_href: format!("/entries/new?start={today}{user_q}"),
            vacation,
            can_edit: user.can_edit(),
            user_field: user_field(&shown),
            user_q: shown.query('?'),
            other_name: shown.other_name,
            picker: shown.picker,
        }),
    ))
}

// ---------------------------------------------------------------------------
// The week
// ---------------------------------------------------------------------------

/// What the week list is filtered on: `?project=`, `?client=` (the client
/// of the entry's project) and `?tag=`, each an id; empty means no filter.
#[derive(Debug, Default, Clone, Copy)]
struct Filter {
    project: Option<i64>,
    client: Option<i64>,
    tag: Option<i64>,
}

impl Filter {
    /// The filter the query says. A value that is not a number is "not
    /// found", never a quiet "no filter".
    fn read(uri: &Uri) -> Result<Filter, ApiError> {
        let id = |key: &str| -> Result<Option<i64>, ApiError> {
            match query_value(uri, key).map(|v| v.trim().to_string()) {
                None => Ok(None),
                Some(v) if v.is_empty() => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|_| ApiError::NotFound),
            }
        };
        Ok(Filter {
            project: id("project")?,
            client: id("client")?,
            tag: id("tag")?,
        })
    }

    fn active(&self) -> bool {
        self.project.is_some() || self.client.is_some() || self.tag.is_some()
    }

    /// Whether the entry (with its tags) passes every filter that is set.
    fn matches(&self, v: &EntryView, tags: &[Tag]) -> bool {
        self.project.is_none_or(|p| v.entry.project_id == Some(p))
            && self
                .client
                .is_none_or(|c| v.project.as_ref().and_then(|p| p.client_id) == Some(c))
            && self.tag.is_none_or(|t| tags.iter().any(|x| x.id == t))
    }

    /// `&project=..&client=..&tag=..` for the links that keep the filter.
    fn query(&self) -> String {
        let mut q = String::new();
        for (key, value) in [
            ("project", self.project),
            ("client", self.client),
            ("tag", self.tag),
        ] {
            if let Some(v) = value {
                q.push_str(&format!("&{key}={v}"));
            }
        }
        q
    }
}

/// The options the filter bar offers, with the picked ones selected.
fn filter_options(
    c: &rusqlite::Connection,
    oid: i64,
    filter: Filter,
) -> rusqlite::Result<WeekFilter> {
    let pick = |id: i64, picked: Option<i64>| picked == Some(id);
    Ok(WeekFilter {
        projects: projects::list(c, oid, true)?
            .into_iter()
            .map(|p| FilterChoice {
                selected: pick(p.id, filter.project),
                id: p.id,
                name: p.name,
            })
            .collect(),
        clients: crate::clients::list(c, oid, true)?
            .into_iter()
            .map(|x| FilterChoice {
                selected: pick(x.id, filter.client),
                id: x.id,
                name: x.name,
            })
            .collect(),
        tags: tags::list(c, oid)?
            .into_iter()
            .map(|t| FilterChoice {
                selected: pick(t.id, filter.tag),
                id: t.id,
                name: t.name,
            })
            .collect(),
        active: filter.active(),
    })
}

async fn week_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<WeekPage>)> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let shown = shown_person(&core, &user, &scope, query_value(&uri, "user")).await?;
    let filter = Filter::read(&uri)?;
    let uid = shown.user_id;
    let user_q = shown.query('&');
    let keep_q = format!("{user_q}{}", filter.query());
    let tz = period::tz_of(&scope.org);
    let this_week = period::iso_week(period::local_date(now, &tz));
    let week = query_value(&uri, "week")
        .and_then(|w| IsoWeek::parse(&w))
        .unwrap_or(this_week);
    let (from, to) = week_bounds(week, &tz);
    let days = week.days();
    let (monday, sunday) = (days[0], days[6]);
    let (views, target, absent, tag_map, options) = core
        .with_conn(move |c| {
            org::ensure_member(c, uid)?;
            let target = org::target_plan(c, uid)?;
            let views = list_range(c, oid, uid, from, to, now)?;
            let absent = absences::list_range(c, oid, uid, monday, sunday)?;
            let tag_map = tags::for_entries(c, views.iter().map(|v| v.entry.id))?;
            Ok((
                views,
                target,
                absent,
                tag_map,
                filter_options(c, oid, filter)?,
            ))
        })
        .await?;
    let lines = work_lines(&views, &tz);
    let absence_lines: Vec<AbsenceLine> = absent.iter().map(Absence::line).collect();
    let cal = scope.org.holiday_calendar;
    let week_totals = summary::totals(&lines, &absence_lines, &target, monday, sunday, cal);
    let mut by_day: HashMap<civil::Date, Vec<EntryRow>> = HashMap::new();
    for v in &views {
        let tags_of = tag_map.get(&v.entry.id).map(Vec::as_slice).unwrap_or(&[]);
        if !filter.matches(v, tags_of) {
            continue;
        }
        by_day
            .entry(period::local_date(v.entry.start, &tz))
            .or_default()
            .push(row_of(v, &tz, &tag_map));
    }
    let none_match = filter.active() && by_day.is_empty();
    let groups = days
        .iter()
        .map(|&d| DayGroup {
            label: day_label(d),
            total: period::fmt_hours(logged_s(&summary::totals(
                &lines,
                &absence_lines,
                &TargetPlan::none(),
                d,
                d,
                cal,
            ))),
            rows: by_day.remove(&d).unwrap_or_default(),
            absences: absent
                .iter()
                .filter(|a| a.day == d)
                .map(absences::row_of)
                .collect(),
            add_href: format!("/entries/new?start={d}{user_q}"),
            holiday: period::is_holiday(cal, d),
        })
        .collect();
    let title = week_title(week);
    let (ctx, jar) = PageCtx::build(&core, Some(&user), &jar, title.clone(), "entries", "").await;
    Ok((
        jar,
        HtmlTemplate(WeekPage {
            ctx,
            title,
            prev_href: week_href(week.prev(), &keep_q),
            next_href: week_href(week.next(), &keep_q),
            this_week_href: week_href(this_week, &keep_q),
            is_this_week: week == this_week,
            days: groups,
            strip: strip_of(week, &week_totals, &user_q),
            add_href: format!("/entries/new{}", shown.query('?')),
            week_field: week.to_string(),
            can_edit: user.can_edit(),
            filters: options,
            none_match,
            user_field: user_field(&shown),
            clear_href: format!("/entries?week={week}{user_q}"),
            other_name: shown.other_name,
            picker: shown.picker,
        }),
    ))
}

// ---------------------------------------------------------------------------
// The entry form
// ---------------------------------------------------------------------------

fn form_of(e: &Entry, tz: &TimeZone) -> EntryForm {
    let start = e.start.to_zoned_datetime(tz.clone());
    let end = e.end.map(|t| t.to_zoned_datetime(tz.clone()));
    EntryForm {
        id: e.id,
        date: start.date().to_string(),
        start: start.strftime("%H:%M").to_string(),
        // Only an entry that ends on another day shows its end date; empty
        // means "the start date", so changing the date moves the whole entry.
        end_date: end
            .as_ref()
            .filter(|z| z.date() != start.date())
            .map(|z| z.date().to_string())
            .unwrap_or_default(),
        end: end
            .as_ref()
            .map(|z| z.strftime("%H:%M").to_string())
            .unwrap_or_default(),
        duration: String::new(),
        project_id: e.project_id,
        description: e.description.clone(),
        tag_ids: Vec::new(),
        tags_posted: false,
        error: String::new(),
        running: e.end.is_none(),
    }
}

/// A new form, filled from `?start=YYYY-MM-DD` or `?start=YYYY-MM-DDTHH:MM`
/// when given (anything else is ignored), else today.
fn new_form(start: Option<String>, today: civil::Date) -> EntryForm {
    let mut form = EntryForm {
        id: 0,
        date: today.to_string(),
        start: String::new(),
        end_date: String::new(),
        end: String::new(),
        duration: String::new(),
        project_id: None,
        description: String::new(),
        tag_ids: Vec::new(),
        tags_posted: false,
        error: String::new(),
        running: false,
    };
    if let Some(s) = start {
        let (date, time) = s.split_once('T').unwrap_or((s.as_str(), ""));
        let utc = TimeZone::UTC;
        if period::parse_local(date, "00:00", &utc).is_ok() {
            form.date = date.to_string();
            if period::parse_local(date, time, &utc).is_ok() {
                form.start = time.to_string();
            }
        }
    }
    form
}

/// Whose entry the edit page shows: the mode and the person.
#[derive(Clone, Copy)]
struct Whose {
    mode: Mode,
    person: i64,
}

impl Whose {
    fn of(entry: &Entry, mode: Mode) -> Self {
        Whose {
            mode,
            person: entry.user_id,
        }
    }

    /// `&user=<id>` for another person's pages, else empty.
    fn user_q(&self) -> String {
        access::user_query(self.person, self.mode, '&')
    }
}

#[allow(clippy::too_many_arguments)]
async fn render_edit(
    core: &Core,
    oid: i64,
    user: &CurrentUser,
    jar: &SignedCookieJar,
    tz: &TimeZone,
    now: Timestamp,
    whose: Whose,
    form: EntryForm,
    entry: Option<&Entry>,
    break_form: BreakForm,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<EditPage>)> {
    let current_project = entry.and_then(|e| e.project_id);
    let entry_id = entry.map(|e| e.id);
    // The tags ticked: what was posted, else the entry's own.
    let posted = form.tags_posted.then(|| form.tag_ids.clone());
    let (all, breaks, other_name, tag_choices, client_names) = core
        .with_conn(move |c| {
            let mut all = projects::list(c, oid, false)?;
            // An archived project stays on the entry that has it.
            if let Some(pid) = current_project
                && !all.iter().any(|p| p.id == pid)
                && let Some(p) = projects::get(c, oid, pid)?
            {
                all.push(p);
            }
            let breaks = match entry_id {
                Some(id) => breaks::breaks_for(c, oid, id)?,
                None => Vec::new(),
            };
            let other_name = match whose.mode {
                Mode::Own => String::new(),
                Mode::Other => org::member(c, whose.person)?
                    .map(|m| m.display_name)
                    .unwrap_or_default(),
            };
            let ticked = match (posted, entry_id) {
                (Some(ids), _) => ids,
                (None, Some(id)) => tag_ids(c, id)?,
                (None, None) => Vec::new(),
            };
            let tag_choices = tags::list(c, oid)?
                .into_iter()
                .map(|t| TagChoice {
                    checked: ticked.contains(&t.id),
                    id: t.id,
                    name: t.name,
                })
                .collect();
            let client_names = crate::clients::names(c, oid)?;
            Ok((all, breaks, other_name, tag_choices, client_names))
        })
        .await?;
    let info = entry.map(|e| EntryInfo {
        source: source_label(e.source).to_string(),
        review: review_of(e),
        locked: e.locked && e.is_automatic(),
        net: period::fmt_hours(net_of(e, &breaks, now)),
        delete_action: format!("/entries/{}/delete", e.id),
        breaks_action: format!("/entries/{}/breaks", e.id),
    });
    let break_rows = breaks
        .iter()
        .map(|b| BreakRow {
            label: break_label(b, tz),
            delete_action: format!("/entries/{}/breaks/{}/delete", b.entry_id, b.id),
        })
        .collect();
    let title = match entry {
        Some(_) => i18n::t("entries.edit_title"),
        None => i18n::t("entries.add_title"),
    };
    let back_href = match entry {
        Some(e) => week_href(
            period::iso_week(period::local_date(e.start, tz)),
            &whose.user_q(),
        ),
        None => format!(
            "/entries{}",
            access::user_query(whose.person, whose.mode, '?')
        ),
    };
    let (ctx, jar) = PageCtx::build(core, Some(user), jar, title, "entries", "").await;
    let projects = choices(&all, form.project_id, &client_names);
    Ok((
        jar,
        HtmlTemplate(EditPage {
            ctx,
            title: title.to_string(),
            back_href,
            form,
            projects,
            tags: tag_choices,
            info,
            breaks: break_rows,
            break_form,
            can_edit: user.can_edit(),
            can_delete: user.can_edit() && whose.mode == Mode::Own,
            user_field: if entry.is_none() && whose.mode == Mode::Other {
                whose.person.to_string()
            } else {
                String::new()
            },
            other_name,
        }),
    ))
}

fn break_label(b: &Break, tz: &TimeZone) -> String {
    match (b.minutes, b.start, b.end) {
        (Some(m), _, _) => i18n::tf("breaks.minutes_label", &[("minutes", &m.to_string())]),
        (None, Some(s), Some(e)) => {
            format!("{}\u{2013}{}", period::fmt_hm(s, tz), period::fmt_hm(e, tz))
        }
        (None, Some(s), None) => format!(
            "{}\u{2013} ({})",
            period::fmt_hm(s, tz),
            i18n::t("breaks.open")
        ),
        _ => String::new(),
    }
}

/// The person a new entry is for (`user` in the query or the form), if the
/// user may add one for them.
async fn new_for(
    core: &Core,
    user: &CurrentUser,
    scope: &OrgScope,
    asked: Option<String>,
    posting: bool,
) -> ApiResult<Whose> {
    let shown = if posting {
        shown_person_for_write(core, user, scope, asked).await?
    } else {
        shown_person(core, user, scope, asked).await?
    };
    access::require_write(user)?;
    Ok(Whose {
        mode: shown.mode,
        person: shown.user_id,
    })
}

async fn new_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<impl IntoResponse> {
    let now = puffin.clock.now();
    let whose = new_for(&core, &user, &scope, query_value(&uri, "user"), false).await?;
    let tz = period::tz_of(&scope.org);
    let form = new_form(query_value(&uri, "start"), period::local_date(now, &tz));
    render_edit(
        &core,
        scope.id(),
        &user,
        &jar,
        &tz,
        now,
        whose,
        form,
        None,
        BreakForm::default(),
    )
    .await
}

/// After a save: back to the week the entry is in (another person's week
/// for them, `user_q`).
fn saved(
    jar: SignedCookieJar,
    key: &'static str,
    start: Timestamp,
    tz: &TimeZone,
    user_q: &str,
) -> Response {
    let jar = flash(jar, "success", i18n::t(key));
    let week = period::iso_week(period::local_date(start, tz));
    (jar, Redirect::to(&week_href(week, user_q))).into_response()
}

async fn create(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let whose = new_for(&core, &user, &scope, form_value(&body, "user"), true).await?;
    let tz = period::tz_of(&scope.org);
    let mut form = read_form(&body, new_form(None, period::local_date(now, &tz)));
    let key = match form_times(&form, &tz) {
        Err(key) => key,
        Ok((start, end)) => {
            let input = EntryInput {
                project_id: form.project_id,
                description: form.description.clone(),
                start,
                end,
                tag_ids: form.tag_ids.clone(),
            };
            let (actor, person) = (Actor::User(user.id), whose.person);
            let added = core
                .with_conn(move |c| {
                    Ok(write(c, || {
                        super::insert(c, now, actor, oid, person, &input, Source::Manual)
                    }))
                })
                .await?;
            match added {
                Ok(_) => return Ok(saved(jar, "entries.added", start, &tz, &whose.user_q())),
                Err(e) => error_key(&e).ok_or_else(|| fatal(e))?,
            }
        }
    };
    form.error = i18n::t(key).to_string();
    let page = render_edit(
        &core,
        scope.id(),
        &user,
        &jar,
        &tz,
        now,
        whose,
        form,
        None,
        BreakForm::default(),
    )
    .await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

async fn edit_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let tz = period::tz_of(&scope.org);
    let (entry, mode) = load_entry(&core, &user, &scope, id, Want::View).await?;
    let form = form_of(&entry, &tz);
    render_edit(
        &core,
        scope.id(),
        &user,
        &jar,
        &tz,
        puffin.clock.now(),
        Whose::of(&entry, mode),
        form,
        Some(&entry),
        BreakForm::default(),
    )
    .await
}

async fn save(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let tz = period::tz_of(&scope.org);
    let (entry, mode) = load_entry(&core, &user, &scope, id, Want::Edit).await?;
    let whose = Whose::of(&entry, mode);
    let mut form = read_form(&body, form_of(&entry, &tz));
    move_end_date(&mut form, &form_of(&entry, &tz));
    let key = match form_times(&form, &tz).map(|times| keep_stored(&form, &entry, &tz, times)) {
        Err(key) => key,
        Ok((start, end)) => {
            let project_id = form.project_id;
            let description = form.description.clone();
            let posted = form.tags_posted.then(|| form.tag_ids.clone());
            let actor = Actor::User(user.id);
            let result = core
                .with_conn(move |c| {
                    // A form that does not list the tags (a program's post)
                    // leaves the entry's own as they are.
                    let input = EntryInput {
                        project_id,
                        description,
                        start,
                        end,
                        tag_ids: match posted {
                            Some(ids) => ids,
                            None => tag_ids(c, id)?,
                        },
                    };
                    Ok(super::update(c, now, actor, oid, id, &input))
                })
                .await?;
            match result {
                Ok(()) => return Ok(saved(jar, "entries.saved", start, &tz, &whose.user_q())),
                Err(e) => error_key(&e).ok_or_else(|| fatal(e))?,
            }
        }
    };
    form.error = i18n::t(key).to_string();
    let page = render_edit(
        &core,
        scope.id(),
        &user,
        &jar,
        &tz,
        now,
        whose,
        form,
        Some(&entry),
        BreakForm::default(),
    )
    .await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

/// An entry across midnight that gets only a new date moves as a whole: when
/// the date changes and the end date is the one the form showed, the end
/// date moves by as many days as the date. Without this the end would stay
/// behind, before the new start.
fn move_end_date(form: &mut EntryForm, shown: &EntryForm) {
    if shown.end_date.is_empty() || form.end_date != shown.end_date || form.date == shown.date {
        return;
    }
    let parse = |s: &str| s.parse::<civil::Date>().ok();
    let (Some(old), Some(new), Some(end)) = (
        parse(&shown.date),
        parse(&form.date),
        parse(&shown.end_date),
    ) else {
        return;
    };
    if let Ok(moved) = end.checked_add(new - old) {
        form.end_date = moved.to_string();
    }
}

/// The times to save: a start or end the form shows unchanged keeps the
/// stored time. A local time can name two moments (the hour repeated in
/// autumn); the form shows only the clock time, so reading it back could
/// move an untouched entry by an hour.
fn keep_stored(
    form: &EntryForm,
    entry: &Entry,
    tz: &TimeZone,
    (start, end): (Timestamp, Option<Timestamp>),
) -> (Timestamp, Option<Timestamp>) {
    let shown = form_of(entry, tz);
    let start = if form.date == shown.date && form.start == shown.start {
        entry.start
    } else {
        start
    };
    let end_date = if form.end_date.is_empty() {
        &form.date
    } else {
        &form.end_date
    };
    let shown_end_date = if shown.end_date.is_empty() {
        &shown.date
    } else {
        &shown.end_date
    };
    let end = if form.duration.is_empty()
        && entry.end.is_some()
        && form.end == shown.end
        && end_date == shown_end_date
    {
        entry.end
    } else {
        end
    };
    (start, end)
}

async fn delete_entry(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let tz = period::tz_of(&scope.org);
    let (entry, mode) = load_entry(&core, &user, &scope, id, Want::Edit).await?;
    // A deletion leaves nothing to approve: only the person deletes.
    if mode == Mode::Other {
        return Err(ApiError::Forbidden);
    }
    let actor = Actor::User(user.id);
    core.with_conn(move |c| Ok(super::delete(c, now, actor, oid, id)))
        .await?
        .map_err(fatal)?;
    Ok(saved(jar, "entries.deleted", entry.start, &tz, ""))
}

// ---------------------------------------------------------------------------
// Breaks
// ---------------------------------------------------------------------------

/// A clock time of a break on the entry's day; a time before the entry's
/// start on an entry that runs past midnight is the next day's.
fn break_time(time: &str, entry: &Entry, tz: &TimeZone, now: Timestamp) -> Option<Timestamp> {
    let day = period::local_date(entry.start, tz);
    let t = period::parse_local(&day.to_string(), time, tz).ok()?;
    // A running entry reaches until now.
    let spans_days = period::local_date(entry.end.unwrap_or(now), tz) > day;
    if t < entry.start && spans_days {
        let next = day.tomorrow().ok()?;
        return period::parse_local(&next.to_string(), time, tz).ok();
    }
    Some(t)
}

fn read_break(
    body: &[u8],
    entry: &Entry,
    tz: &TimeZone,
    now: Timestamp,
) -> (BreakForm, Result<BreakSpan, &'static str>) {
    let field = |key: &str| form_value(body, key).unwrap_or_default().trim().to_string();
    let form = BreakForm {
        start: field("start"),
        end: field("end"),
        minutes: field("minutes"),
        error: String::new(),
    };
    let span = if !form.minutes.is_empty() {
        match form.minutes.parse::<i64>() {
            Ok(m) if (1..=MAX_ENTRY_SECONDS / 60).contains(&m) => Ok(BreakSpan::Minutes(m)),
            _ => Err("breaks.err_minutes"),
        }
    } else if !form.start.is_empty() || !form.end.is_empty() {
        match (
            break_time(&form.start, entry, tz, now),
            break_time(&form.end, entry, tz, now),
        ) {
            (Some(a), Some(b)) => Ok(BreakSpan::Range(a, b)),
            _ => Err("breaks.err_time"),
        }
    } else {
        Err("breaks.err_empty")
    };
    (form, span)
}

async fn add_break(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    let tz = period::tz_of(&scope.org);
    let (entry, mode) = load_entry(&core, &user, &scope, id, Want::Edit).await?;
    let (mut break_form, span) = read_break(&body, &entry, &tz, now);
    let key = match span {
        Err(key) => key,
        Ok(span) => {
            let actor = Actor::User(user.id);
            let added = core
                .with_conn(move |c| Ok(breaks::add_break(c, now, actor, oid, id, span)))
                .await?;
            match added {
                Ok(_) => {
                    let jar = flash(jar, "success", i18n::t("breaks.added"));
                    return Ok((jar, Redirect::to(&format!("/entries/{id}"))).into_response());
                }
                Err(e) => error_key(&e).ok_or_else(|| fatal(e))?,
            }
        }
    };
    break_form.error = i18n::t(key).to_string();
    let form = form_of(&entry, &tz);
    let whose = Whose::of(&entry, mode);
    let page = render_edit(
        &core,
        scope.id(),
        &user,
        &jar,
        &tz,
        now,
        whose,
        form,
        Some(&entry),
        break_form,
    )
    .await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

async fn delete_break(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path((id, bid)): Path<(i64, i64)>,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    load_entry(&core, &user, &scope, id, Want::Edit).await?;
    let actor = Actor::User(user.id);
    core.with_conn(move |c| Ok(breaks::delete_break(c, now, actor, oid, id, bid)))
        .await?
        .map_err(fatal)?;
    let jar = flash(jar, "success", i18n::t("breaks.deleted"));
    Ok((jar, Redirect::to(&format!("/entries/{id}"))).into_response())
}

// ---------------------------------------------------------------------------
// The timer buttons
// ---------------------------------------------------------------------------

/// Back to Today, with the outcome as a message.
fn to_today(jar: SignedCookieJar, kind: &str, key: &'static str) -> Response {
    (flash(jar, kind, i18n::t(key)), Redirect::to("/")).into_response()
}

fn timer_failed(jar: SignedCookieJar, e: EntryError) -> ApiResult<Response> {
    match error_key(&e) {
        Some(key) => Ok(to_today(jar, "error", key)),
        None => Err(fatal(e)),
    }
}

async fn timer_start(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    access::require_write(&user)?;
    let now = puffin.clock.now();
    let project_id = project_field(&body);
    let description = form_value(&body, "description").unwrap_or_default();
    let uid = user.id;
    let started = core
        .with_conn(move |c| {
            // The person's own timer runs in their own organisation, also
            // when an administrator has chosen another one.
            let org_id = org::member_org(c, uid)?;
            Ok(timer::start_timer(
                c,
                now,
                Actor::User(uid),
                org_id,
                uid,
                project_id,
                &description,
            ))
        })
        .await?;
    match started {
        Ok(_) => Ok(Redirect::to("/").into_response()),
        Err(e) => timer_failed(jar, e),
    }
}

/// Stops the user's running entry (in their own organisation, also when an
/// administrator has chosen another one), or with `user=<id>` in the form,
/// the running entry of a person an administrator may change: that stop is
/// by another ([`timer::StopReason::Other`]), so the person looks at it.
async fn timer_stop(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    let oid = scope.id();
    let now = puffin.clock.now();
    // No `user` is the person's own Stop button, never "the first member".
    let asked = form_value(&body, "user").filter(|v| !v.trim().is_empty());
    let (person, mode, home) = match asked {
        None => (user.id, Mode::Own, "/".to_string()),
        Some(asked) => {
            let shown = shown_person(&core, &user, &scope, Some(asked)).await?;
            (shown.user_id, shown.mode, format!("/{}", shown.query('?')))
        }
    };
    access::require_write(&user)?;
    let actor = Actor::User(user.id);
    let stopped = core
        .with_conn(move |c| {
            Ok(match mode {
                Mode::Own => {
                    let org_id = org::member_org(c, person)?;
                    timer::stop_timer(c, now, actor, org_id, person, timer::StopReason::Person)
                }
                // A stop by another never drops the person's entry: one that
                // started this very second is left running ("just started",
                // see `timer`).
                Mode::Other => {
                    timer::stop_timer(c, now, actor, oid, person, timer::StopReason::Other)
                }
            })
        })
        .await?;
    match stopped {
        Ok(Some(_)) => Ok((
            flash(jar, "success", i18n::t("timer.stopped")),
            Redirect::to(&home),
        )
            .into_response()),
        Ok(None) => Ok(Redirect::to(&home).into_response()),
        Err(e) => match error_key(&e) {
            Some(key) => {
                Ok((flash(jar, "error", i18n::t(key)), Redirect::to(&home)).into_response())
            }
            None => Err(fatal(e)),
        },
    }
}

/// The Pause and Resume button posts what it showed (`action=start` or
/// `end`), so a page that is out of date never does the opposite. A post
/// without one (a page cached from before) changes nothing and asks for a
/// reload.
async fn timer_break(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    body: Bytes,
) -> ApiResult<Response> {
    access::require_write(&user)?;
    let now = puffin.clock.now();
    let uid = user.id;
    let button = match form_value(&body, "action").as_deref() {
        Some("start") => breaks::BreakButton::Start,
        Some("end") => breaks::BreakButton::End,
        _ => return Ok(to_today(jar, "error", "timer.break_stale")),
    };
    let done = core
        .with_conn(move |c| {
            let org_id = org::member_org(c, uid)?;
            Ok(breaks::break_button(
                c,
                now,
                Actor::User(uid),
                org_id,
                uid,
                button,
            ))
        })
        .await?;
    match done {
        Ok(true) => Ok(Redirect::to("/").into_response()),
        Ok(false) => Ok(to_today(
            jar,
            "error",
            match button {
                breaks::BreakButton::Start => "timer.break_open",
                breaks::BreakButton::End => "timer.break_none",
            },
        )),
        Err(e) => timer_failed(jar, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("7:30"), Some(7 * 3600 + 1800));
        assert_eq!(parse_duration("0:45"), Some(45 * 60));
        assert_eq!(parse_duration("7,5"), Some(7 * 3600 + 1800));
        assert_eq!(parse_duration("7.25"), Some(7 * 3600 + 900));
        assert_eq!(parse_duration("8"), Some(8 * 3600));
        assert_eq!(parse_duration(" 1:05 "), Some(3900));
        for bad in [
            "", ":", "7:", ":30", "7:5", "7:60", "7,", "7,123", "-1", "1e3", "x", "1:30:00",
            "9999", "7 30", "٣",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn new_form_reads_start_strictly() {
        let today = civil::date(2026, 12, 11);
        let f = new_form(Some("2026-12-07T08:30".into()), today);
        assert_eq!((f.date.as_str(), f.start.as_str()), ("2026-12-07", "08:30"));
        let f = new_form(Some("2026-12-07".into()), today);
        assert_eq!((f.date.as_str(), f.start.as_str()), ("2026-12-07", ""));
        for bad in ["2026-13-01", "x", "07.12.2026", ""] {
            let f = new_form(Some(bad.into()), today);
            assert_eq!(
                (f.date.as_str(), f.start.as_str()),
                ("2026-12-11", ""),
                "{bad}"
            );
        }
        // A bad time keeps the date and leaves the time empty.
        let f = new_form(Some("2026-12-07T25:00".into()), today);
        assert_eq!((f.date.as_str(), f.start.as_str()), ("2026-12-07", ""));
    }
}
