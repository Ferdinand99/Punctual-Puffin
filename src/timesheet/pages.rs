//! The timesheet page and the Word download.
//!
//! - `GET /timesheet?user=&from=&to=&preset=week|month` shows the sheet for
//!   a period (this week when nothing is asked).
//! - `GET /timesheet.docx?…&signature=true` gives the Word file. When the
//!   period has entries that need a look or still run, or a day with both a
//!   full day of absence and work, and `confirm=1` is missing, it shows a
//!   page that lists them and asks first. Each file handed out is a row in
//!   `exports` and in the audit log.
//!
//! A person sees their own sheet; an administrator who may see everyone's
//! time picks the person with `?user=` (`crate::access`). Anyone else's
//! sheet is "not found".

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{Timestamp, ToSpan as _, civil};
use rusqlite::{Connection, params};
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::PageCtx;
use vole_kit::state::Core;

use super::{
    Options, PeriodError, Row, SumLine, Timesheet, build, check_period, docx, file_name, kind_text,
    mark_text, project_text, sum_lines, target_days, vacation_line, week_title,
};
use crate::Puffin;
use crate::access::{self, Picker, Shown};
use crate::audit::{Actor, Subject, record_at};
use crate::db::{ts, write};
use crate::org::{self, Org};
use crate::period;
use crate::review;

/// The media type of a `.docx` file.
pub const DOCX_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// The routes of the timesheet.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/timesheet", on_get(page))
        .route("/timesheet.docx", on_get(download))
}

// ---------------------------------------------------------------------------
// The period asked for
// ---------------------------------------------------------------------------

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
}

fn truthy(v: Option<String>) -> bool {
    v.is_some_and(|v| matches!(v.trim(), "true" | "on" | "1" | "yes"))
}

fn parse_day(s: &str) -> Option<civil::Date> {
    // The same strict form the other forms use (`YYYY-MM-DD`).
    period::parse_local(s.trim(), "00:00", &jiff::tz::TimeZone::UTC)
        .ok()
        .map(|t| t.to_zoned(jiff::tz::TimeZone::UTC).date())
}

/// The ISO week of `today`, Monday to Sunday.
fn this_week(today: civil::Date) -> (civil::Date, civil::Date) {
    let days = period::iso_week(today).days();
    (days[0], days[6])
}

/// The calendar month of `d`.
fn month_of(d: civil::Date) -> (civil::Date, civil::Date) {
    (d.first_of_month(), d.last_of_month())
}

/// The period the query asks for, or the catalog key of what is wrong with
/// it. `from` and `to` win; else `preset=month` is this month, and anything
/// else this week.
fn asked_period(uri: &Uri, today: civil::Date) -> Result<(civil::Date, civil::Date), &'static str> {
    let field = |k: &str| query_value(uri, k).filter(|v| !v.trim().is_empty());
    match (field("from"), field("to")) {
        (None, None) => Ok(match field("preset").as_deref() {
            Some("month") => month_of(today),
            _ => this_week(today),
        }),
        (Some(f), Some(t)) => {
            let from = parse_day(&f).ok_or("timesheet.err_date")?;
            let to = parse_day(&t).ok_or("timesheet.err_date")?;
            check_period(from, to).map_err(|e| match e {
                PeriodError::Reversed => "timesheet.err_reversed",
                PeriodError::TooLong => "timesheet.err_too_long",
            })?;
            Ok((from, to))
        }
        _ => Err("timesheet.err_date"),
    }
}

/// The periods before and after: a whole calendar month moves by a month,
/// anything else by its own length.
fn neighbours(
    from: civil::Date,
    to: civil::Date,
) -> ((civil::Date, civil::Date), (civil::Date, civil::Date)) {
    if from == from.first_of_month() && to == from.last_of_month() {
        let prev = from.checked_sub(1.month()).unwrap_or(from);
        let next = from.checked_add(1.month()).unwrap_or(from);
        return (month_of(prev), month_of(next));
    }
    let len = i64::from((to - from).get_days()) + 1;
    let shift = |d: civil::Date, n: i64| d.checked_add(n.days()).unwrap_or(d);
    (
        (shift(from, -len), shift(to, -len)),
        (shift(from, len), shift(to, len)),
    )
}

fn sheet_href(path: &str, from: civil::Date, to: civil::Date, user_q: &str) -> String {
    format!("{path}?from={from}&to={to}{user_q}")
}

// ---------------------------------------------------------------------------
// What the templates show
// ---------------------------------------------------------------------------

/// One row of a day.
pub struct RowView {
    /// The project, or the kind of absence.
    pub activity: String,
    pub from: String,
    pub to: String,
    /// `30 min`, or empty.
    pub pause: String,
    pub hours: String,
    pub text: String,
    pub marks: Vec<String>,
    /// Needs a look (the mark is shown as a warning).
    pub review: bool,
    pub absence: bool,
}

/// One day.
pub struct DayView {
    pub label: String,
    pub rows: Vec<RowView>,
    pub total: String,
    pub holiday: bool,
    pub conflict: bool,
    /// A full day of absence on a public holiday.
    pub holiday_absence: bool,
    /// Work was logged, but none of it counts.
    pub only_uncounted: bool,
}

/// One week.
pub struct WeekView {
    pub title: String,
    pub days: Vec<DayView>,
    pub sums: Vec<SumLine>,
}

/// One project in the hours per project.
pub struct ProjectView {
    pub name: String,
    pub hours: String,
    pub counts: bool,
}

/// One item that needs a look before an export.
pub struct UncheckedView {
    pub day: String,
    pub what: String,
    pub reason: String,
}

#[derive(Template)]
#[template(path = "timesheet.html")]
struct SheetPage {
    ctx: PageCtx,
    /// `07.12.2026–13.12.2026`.
    period_label: String,
    from: String,
    to: String,
    /// What is wrong with the period asked for (then this week is shown).
    error: String,
    prev_href: String,
    next_href: String,
    week_href: String,
    month_href: String,
    /// The target line under the title; empty without a target.
    target_line: String,
    weeks: Vec<WeekView>,
    period_sums: Vec<SumLine>,
    projects: Vec<ProjectView>,
    projects_total: String,
    vacation: Vec<String>,
    needs_review: usize,
    running: usize,
    conflict_days: Vec<String>,
    holiday_absence_days: Vec<String>,
    review_href: String,
    /// The person's id when it is not the viewer (a hidden field), else empty.
    user_field: String,
    other_name: String,
    picker: Option<Picker>,
}

#[derive(Template)]
#[template(path = "timesheet_confirm.html")]
struct ConfirmPage {
    ctx: PageCtx,
    period_label: String,
    needs_review: usize,
    running: usize,
    items: Vec<UncheckedView>,
    conflict_days: Vec<String>,
    holiday_absence_days: Vec<String>,
    vacation: Vec<String>,
    review_href: String,
    back_href: String,
    download_href: String,
    other_name: String,
}

fn day_label(d: civil::Date) -> String {
    i18n::fmt_weekday_day_month_in(i18n::current(), d)
}

fn period_label(from: civil::Date, to: civil::Date) -> String {
    format!(
        "{}\u{2013}{}",
        i18n::fmt_date_in(i18n::current(), from),
        i18n::fmt_date_in(i18n::current(), to)
    )
}

fn row_view(r: &Row) -> RowView {
    let lang = i18n::current();
    match r {
        Row::Work {
            project,
            from,
            to,
            break_min,
            seconds,
            description,
            marks,
            ..
        } => RowView {
            activity: project_text(lang, project.as_deref()),
            from: from.clone(),
            to: to.clone(),
            pause: if *break_min > 0 {
                i18n::tf("sheet.break_min", &[("n", &break_min.to_string())])
            } else {
                String::new()
            },
            hours: if marks.contains(&super::Mark::Running) {
                "\u{2013}".to_string()
            } else {
                period::fmt_hours(*seconds)
            },
            text: description.clone(),
            review: marks
                .iter()
                .any(|m| matches!(m, super::Mark::NeedsReview(_))),
            marks: marks.iter().map(|m| mark_text(lang, m)).collect(),
            absence: false,
        },
        Row::Absence {
            kind,
            full_day,
            seconds,
            note,
            marks,
        } => RowView {
            activity: kind_text(lang, *kind, *full_day),
            from: String::new(),
            to: String::new(),
            pause: String::new(),
            hours: period::fmt_hours(*seconds),
            text: note.clone(),
            review: !marks.is_empty(),
            marks: marks.iter().map(|m| mark_text(lang, m)).collect(),
            absence: true,
        },
    }
}

/// The vacation lines in the person's language, each as of its date.
fn vacation_lines(sheet: &Timesheet) -> Vec<String> {
    let lang = i18n::current();
    sheet
        .vacation
        .iter()
        .filter_map(|v| vacation_line(lang, v, &i18n::fmt_date_in(lang, v.as_of)))
        .collect()
}

fn weeks_view(sheet: &Timesheet) -> Vec<WeekView> {
    let lang = i18n::current();
    sheet
        .weeks
        .iter()
        .map(|w| WeekView {
            title: week_title(lang, w),
            days: w
                .days
                .iter()
                .map(|d| DayView {
                    label: day_label(d.date),
                    rows: d.rows.iter().map(row_view).collect(),
                    total: period::fmt_hours(d.sum_s()),
                    holiday: d.holiday,
                    conflict: d.conflict,
                    holiday_absence: d.holiday_absence,
                    only_uncounted: d.only_uncounted(),
                })
                .collect(),
            sums: sum_lines(lang, &w.totals, Some(target_days(w))),
        })
        .collect()
}

fn unchecked_view(sheet: &Timesheet) -> Vec<UncheckedView> {
    let lang = i18n::current();
    sheet
        .unchecked
        .iter()
        .map(|u| {
            let what = match u.absence {
                Some(kind) => kind_text(lang, kind, false),
                None => format!(
                    "{} {}\u{2013}{}",
                    project_text(lang, u.project.as_deref()),
                    u.from,
                    u.to
                ),
            };
            let reason = match (u.reason, u.running) {
                (Some(r), _) => review::reason_label(r).to_string(),
                (None, true) => i18n::t("sheet.mark_running").to_string(),
                (None, false) => i18n::t("sheet.mark_review").to_string(),
            };
            UncheckedView {
                day: day_label(u.date),
                what,
                reason,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn load_org(core: &Core) -> ApiResult<Org> {
    core.with_conn(|c| org::org(c)).await
}

async fn shown_person(
    core: &Core,
    user: &CurrentUser,
    org: &Org,
    asked: Option<String>,
) -> ApiResult<Shown> {
    let (viewer, org2) = (user.clone(), org.clone());
    core.with_conn(move |c| access::shown(c, &viewer, &org2, asked.as_deref()))
        .await?
        .ok_or(ApiError::NotFound)
}

async fn load_sheet(
    core: &Core,
    org: &Org,
    user_id: i64,
    (from, to): (civil::Date, civil::Date),
    now: Timestamp,
    opts: Options,
) -> ApiResult<Timesheet> {
    let org = org.clone();
    core.with_conn(move |c| build(c, &org, user_id, from, to, now, opts))
        .await
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<impl IntoResponse> {
    let now = puffin.clock.now();
    let org = load_org(&core).await?;
    let shown = shown_person(&core, &user, &org, query_value(&uri, "user")).await?;
    let today = period::local_date(now, &period::tz_of(&org));
    let (range, error) = match asked_period(&uri, today) {
        Ok(range) => (range, String::new()),
        Err(key) => (this_week(today), i18n::t(key).to_string()),
    };
    let sheet = load_sheet(&core, &org, shown.user_id, range, now, Options::default()).await?;
    let user_q = shown.query('&');
    let (prev, next) = neighbours(sheet.from, sheet.to);
    let (week_from, week_to) = this_week(today);
    let (month_from, month_to) = month_of(today);
    let lang = i18n::current();
    let target_line = match (sheet.weekly_target_min, sheet.target_varies) {
        (Some(min), _) => i18n::tf("sheet.target", &[("hours", &period::fmt_hours(min * 60))]),
        (None, true) => i18n::t("sheet.target_varies").to_string(),
        (None, false) => String::new(),
    };
    let projects_total: i64 = sheet.projects.iter().map(|p| p.seconds).sum();
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("timesheet.title"),
        "timesheet",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(SheetPage {
            ctx,
            period_label: period_label(sheet.from, sheet.to),
            from: sheet.from.to_string(),
            to: sheet.to.to_string(),
            error,
            prev_href: sheet_href("/timesheet", prev.0, prev.1, &user_q),
            next_href: sheet_href("/timesheet", next.0, next.1, &user_q),
            week_href: sheet_href("/timesheet", week_from, week_to, &user_q),
            month_href: sheet_href("/timesheet", month_from, month_to, &user_q),
            target_line,
            weeks: weeks_view(&sheet),
            period_sums: sum_lines(lang, &sheet.totals, None),
            projects: sheet
                .projects
                .iter()
                .map(|p| ProjectView {
                    name: project_text(lang, p.name.as_deref()),
                    hours: period::fmt_hours(p.seconds),
                    counts: p.counts,
                })
                .collect(),
            projects_total: period::fmt_hours(projects_total),
            vacation: vacation_lines(&sheet),
            needs_review: sheet.needs_review,
            running: sheet.running,
            conflict_days: sheet.conflict_days.iter().map(|d| day_label(*d)).collect(),
            holiday_absence_days: sheet
                .holiday_absence_days
                .iter()
                .map(|d| day_label(*d))
                .collect(),
            review_href: format!("/review{}", shown.query('?')),
            user_field: if shown.is_other() {
                shown.user_id.to_string()
            } else {
                String::new()
            },
            other_name: shown.other_name,
            picker: shown.picker,
        }),
    ))
}

/// Writes the export to `exports` and the audit log, at `now`.
fn log_export(
    conn: &Connection,
    now: Timestamp,
    viewer: i64,
    org_id: i64,
    sheet: &Timesheet,
    person: i64,
) -> rusqlite::Result<()> {
    write(conn, || {
        conn.execute(
            "INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format,
                                  period_from, period_to, needs_review_count, at)
             VALUES (?1, ?2, ?3, 'timesheet', 'docx', ?4, ?5, ?6, ?7)",
            params![
                org_id,
                person,
                viewer,
                sheet.from.to_string(),
                sheet.to.to_string(),
                i64::try_from(sheet.needs_review).unwrap_or(i64::MAX),
                ts(now),
            ],
        )?;
        let id = conn.last_insert_rowid();
        record_at(
            conn,
            now,
            Actor::User(viewer),
            Some(person),
            Subject::Export(id),
            "export",
            None,
            Some(&json!({
                "kind": "timesheet",
                "format": "docx",
                "from": sheet.from.to_string(),
                "to": sheet.to.to_string(),
                "needs_review": sheet.needs_review,
                "running": sheet.running,
                "signature": sheet.signature,
            })),
        )?;
        Ok(())
    })
}

async fn download(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    jar: SignedCookieJar,
    method: Method,
    uri: Uri,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let org = load_org(&core).await?;
    let shown = shown_person(&core, &user, &org, query_value(&uri, "user")).await?;
    let today = period::local_date(now, &period::tz_of(&org));
    let range = asked_period(&uri, today).map_err(|key| ApiError::bad_request(i18n::t(key)))?;
    let opts = Options {
        signature: truthy(query_value(&uri, "signature")),
    };
    let sheet = load_sheet(&core, &org, shown.user_id, range, now, opts).await?;
    let user_q = shown.query('&');

    if sheet.needs_confirm() && !truthy(query_value(&uri, "confirm")) {
        let mut download_href = sheet_href("/timesheet.docx", sheet.from, sheet.to, &user_q);
        if opts.signature {
            download_href.push_str("&signature=true");
        }
        download_href.push_str("&confirm=1");
        let (ctx, jar) = PageCtx::build(
            &core,
            Some(&user),
            &jar,
            i18n::t("timesheet.confirm_title"),
            "timesheet",
            "",
        )
        .await;
        let page = ConfirmPage {
            ctx,
            period_label: period_label(sheet.from, sheet.to),
            needs_review: sheet.needs_review,
            running: sheet.running,
            items: unchecked_view(&sheet),
            conflict_days: sheet.conflict_days.iter().map(|d| day_label(*d)).collect(),
            holiday_absence_days: sheet
                .holiday_absence_days
                .iter()
                .map(|d| day_label(*d))
                .collect(),
            vacation: vacation_lines(&sheet),
            review_href: format!("/review{}", shown.query('?')),
            back_href: sheet_href("/timesheet", sheet.from, sheet.to, &user_q),
            download_href,
            other_name: shown.other_name,
        };
        return Ok((jar, HtmlTemplate(page)).into_response());
    }

    let bytes = docx::render(&sheet);
    let name = file_name(&sheet);
    let (person, org_id, viewer) = (shown.user_id, org.id, user.id);
    // A HEAD request hands out no file, so it is not an export.
    if method != Method::HEAD {
        core.with_conn(move |c| log_export(c, now, viewer, org_id, &sheet, person))
            .await?;
    }
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .map_err(ApiError::internal)?;
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(DOCX_TYPE)),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn uri(q: &str) -> Uri {
        format!("/timesheet?{q}").parse().unwrap()
    }

    #[test]
    fn the_period_defaults_to_this_week() {
        let today = date(2026, 12, 11);
        assert_eq!(
            asked_period(&uri(""), today),
            Ok((date(2026, 12, 7), date(2026, 12, 13)))
        );
        assert_eq!(
            asked_period(&uri("preset=month"), today),
            Ok((date(2026, 12, 1), date(2026, 12, 31)))
        );
        assert_eq!(
            asked_period(&uri("from=2026-12-09&to=2026-12-11&preset=month"), today),
            Ok((date(2026, 12, 9), date(2026, 12, 11)))
        );
    }

    #[test]
    fn a_bad_period_is_named() {
        let today = date(2026, 12, 11);
        assert_eq!(
            asked_period(&uri("from=2026-12-09"), today),
            Err("timesheet.err_date")
        );
        assert_eq!(
            asked_period(&uri("from=2026-13-09&to=2026-12-11"), today),
            Err("timesheet.err_date")
        );
        assert_eq!(
            asked_period(&uri("from=2026-12-11&to=2026-12-09"), today),
            Err("timesheet.err_reversed")
        );
        assert_eq!(
            asked_period(&uri("from=2020-01-01&to=2026-12-09"), today),
            Err("timesheet.err_too_long")
        );
    }

    #[test]
    fn neighbours_move_by_month_or_by_length() {
        assert_eq!(
            neighbours(date(2026, 12, 1), date(2026, 12, 31)),
            (
                (date(2026, 11, 1), date(2026, 11, 30)),
                (date(2027, 1, 1), date(2027, 1, 31))
            )
        );
        assert_eq!(
            neighbours(date(2026, 12, 7), date(2026, 12, 13)),
            (
                (date(2026, 11, 30), date(2026, 12, 6)),
                (date(2026, 12, 14), date(2026, 12, 20))
            )
        );
    }
}
