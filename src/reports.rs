//! Reports: the hours of one or more people over a period, grouped by
//! project, client, tag, person, day or week, and filtered by project,
//! client or tag. [`build`] makes the model; the page `GET /reports` shows
//! it, and `GET /reports.{csv,pdf,docx}` give it as a file in the language
//! of the person who asks.
//!
//! A report counts finished work the way the rest of the app does (the same
//! entries as `summary::load_range`: on the local day they start, net of
//! breaks, a running entry not yet). Absence is not work and is not in a
//! report; the timesheet has it. An entry with several tags is on the row of
//! each tag, but the total is the sum of the entries, never of the rows.
//!
//! Who is in a report is checked person by person with `access::check`: a
//! person sees their own time; an administrator who may see everyone's time
//! asks for one person (`user=<id>`) or for everyone (`user=all`). Anyone
//! else is "not found".

use std::collections::{BTreeMap, HashMap, HashSet};

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get as on_get;
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::{Timestamp, ZonedDateTime, civil};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::json;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Lang, Tr as _};
use vole_kit::page::PageCtx;
use vole_kit::state::Core;

use crate::Puffin;
use crate::access::{self, Want};
use crate::audit::{Actor, Subject, record_at};
use crate::db::{Status, ts, write};
use crate::entries::{self, EntryView};
use crate::org;
use crate::period::{self, IsoWeek};
use crate::scope::OrgScope;
use crate::timesheet::csv::{self, Dialect};
use crate::timesheet::{self, PeriodError, check_period, docx, pdf};

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

/// What the rows of a report are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    Project,
    Client,
    Tag,
    Person,
    Day,
    Week,
}

impl GroupBy {
    pub const ALL: [GroupBy; 6] = [
        GroupBy::Project,
        GroupBy::Client,
        GroupBy::Tag,
        GroupBy::Person,
        GroupBy::Day,
        GroupBy::Week,
    ];

    /// The value in the query (`group=`).
    pub fn as_str(self) -> &'static str {
        match self {
            GroupBy::Project => "project",
            GroupBy::Client => "client",
            GroupBy::Tag => "tag",
            GroupBy::Person => "person",
            GroupBy::Day => "day",
            GroupBy::Week => "week",
        }
    }

    pub fn parse(s: &str) -> Option<GroupBy> {
        GroupBy::ALL.into_iter().find(|g| g.as_str() == s)
    }

    /// The catalog key of its name ("Prosjekt", "Kunde", …).
    pub fn label_key(self) -> &'static str {
        match self {
            GroupBy::Project => "reports.by_project",
            GroupBy::Client => "reports.by_client",
            GroupBy::Tag => "reports.by_tag",
            GroupBy::Person => "reports.by_person",
            GroupBy::Day => "reports.by_day",
            GroupBy::Week => "reports.by_week",
        }
    }

    /// Rows in time order (days, weeks) rather than by hours.
    fn chronological(self) -> bool {
        matches!(self, GroupBy::Day | GroupBy::Week)
    }
}

/// Which entries a report takes; `None` = all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Filter {
    pub project: Option<i64>,
    pub client: Option<i64>,
    pub tag: Option<i64>,
}

/// What a report covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub user_ids: Vec<i64>,
    pub from: civil::Date,
    pub to: civil::Date,
    pub group_by: GroupBy,
    pub filter: Filter,
}

/// One row of a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportRow {
    /// In the report's language: a name, "Uten prosjekt", "07.12.2026", "Uke 50 2026".
    pub label: String,
    /// The same in the files' plain form: the name, an ISO date, `2026-W50`.
    pub key: String,
    /// Net seconds of the entries on this row.
    pub seconds: i64,
    /// Of those, seconds on projects that count toward the weekly target.
    pub counted_s: i64,
}

/// A report.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub title: String,
    pub from: civil::Date,
    pub to: civil::Date,
    pub group_by: GroupBy,
    /// The people in it, by name.
    pub people: Vec<String>,
    pub rows: Vec<ReportRow>,
    /// The sum of the entries (with tags: each entry once).
    pub total_s: i64,
    pub counted_s: i64,
    /// The filters in words ("Prosjekt: Praksis").
    pub filters: Vec<String>,
    /// Entries in the report that need a look, and entries still running
    /// (not in the sums).
    pub needs_review: usize,
    pub running: usize,
    pub generated_at: ZonedDateTime,
    /// The language of the words in the report and its files.
    pub lang: Lang,
}

impl Report {
    /// Whether the files say that the report is a draft.
    pub fn is_draft(&self) -> bool {
        self.needs_review > 0 || self.running > 0
    }
}

/// One entry as a report counts it.
struct Item {
    user_id: i64,
    date: civil::Date,
    project: Option<(i64, String)>,
    client: Option<(i64, String)>,
    tags: Vec<(i64, String)>,
    seconds: i64,
    counts: bool,
}

/// The tags of the person's entries that start in `[from, to)`.
fn tags_in_range(
    conn: &Connection,
    org_id: i64,
    user_id: i64,
    from: Timestamp,
    to: Timestamp,
) -> rusqlite::Result<HashMap<i64, Vec<(i64, String)>>> {
    let mut stmt = conn.prepare(
        "SELECT et.entry_id, t.id, t.name
           FROM entry_tags et
           JOIN tags t ON t.id = et.tag_id AND t.org_id = ?2
           JOIN time_entries e ON e.id = et.entry_id
          WHERE e.user_id = ?1 AND e.org_id = ?2 AND e.start_at >= ?3 AND e.start_at < ?4
          ORDER BY t.name COLLATE NOCASE, t.id",
    )?;
    let mut out: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
    let rows = stmt.query_map(params![user_id, org_id, ts(from), ts(to)], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (entry, id, name) = row?;
        out.entry(entry).or_default().push((id, name));
    }
    Ok(out)
}

/// The organisation's clients by id.
fn client_names(conn: &Connection, org_id: i64) -> rusqlite::Result<HashMap<i64, String>> {
    let mut stmt = conn.prepare("SELECT id, name FROM clients WHERE org_id = ?1")?;
    stmt.query_map(params![org_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// The name of a client or tag of the organisation, for the filter line.
fn name_of(
    conn: &Connection,
    table: &str,
    org_id: i64,
    id: i64,
) -> rusqlite::Result<Option<String>> {
    // `table` is one of two constants below, never a request value.
    debug_assert!(matches!(table, "clients" | "tags"));
    conn.query_row(
        &format!("SELECT name FROM {table} WHERE id = ?1 AND org_id = ?2"),
        params![id, org_id],
        |r| r.get(0),
    )
    .optional()
}

/// The people a viewer may put in a report: checked one by one; their
/// names. A person the viewer may not see, or who is not in the
/// organisation, is "not found".
fn people(
    conn: &Connection,
    scope: &OrgScope,
    viewer: &CurrentUser,
    user_ids: &[i64],
) -> Result<Vec<(i64, String)>, ApiError> {
    if user_ids.is_empty() {
        return Err(ApiError::NotFound);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for &id in user_ids {
        access::check(conn, viewer, scope, id, Want::View)?;
        let exists: Option<i64> = conn
            .query_row("SELECT id FROM users WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(ApiError::internal)?;
        if exists.is_none() {
            return Err(ApiError::NotFound);
        }
        let member = org::ensure_member(conn, id).map_err(ApiError::internal)?;
        if member.org_id != scope.id() {
            return Err(ApiError::NotFound);
        }
        if seen.insert(id) {
            out.push((id, member.display_name));
        }
    }
    Ok(out)
}

fn tl(lang: Lang, key: &'static str) -> &'static str {
    i18n::t_in(lang, key)
}

fn tlf(lang: Lang, key: &'static str, args: &[(&str, &str)]) -> String {
    i18n::interpolate(tl(lang, key), args)
}

/// A date in the report's language, in figures: `07.12.2026` / `2026-12-07`.
fn date_text(lang: Lang, d: civil::Date) -> String {
    if lang == Lang::NB {
        period::fmt_date_nb(d)
    } else {
        d.to_string()
    }
}

/// A day with its weekday: `ma 07.12.2026` / `Mon 2026-12-07`.
fn day_text(lang: Lang, d: civil::Date) -> String {
    let weekday = if lang == Lang::NB {
        period::weekday_short_nb(d)
    } else {
        i18n::weekday_name_in(lang, d.weekday().to_monday_one_offset(), false)
    };
    format!("{weekday} {}", date_text(lang, d))
}

/// When a report was made: `11.12.2026 kl. 10:00` / `2026-12-11 10:00`.
fn made_text(lang: Lang, z: &ZonedDateTime) -> String {
    let dt = z.datetime();
    let time = format!("{:02}:{:02}", dt.hour(), dt.minute());
    if lang == Lang::NB {
        format!("{} kl. {time}", period::fmt_date_nb(dt.date()))
    } else {
        format!("{} {time}", dt.date())
    }
}

/// The report for `q`, made at `now`, its words in `lang`. Only people
/// `access::check` allows; see [`people`].
pub fn build(
    conn: &Connection,
    scope: &OrgScope,
    viewer: &CurrentUser,
    q: &Query,
    now: Timestamp,
    lang: Lang,
) -> Result<Report, ApiError> {
    check_period(q.from, q.to).map_err(|e| {
        ApiError::bad_request(i18n::t_in(
            lang,
            match e {
                PeriodError::Reversed => "reports.file_err_reversed",
                PeriodError::TooLong => "reports.file_err_too_long",
            },
        ))
    })?;
    let who = people(conn, scope, viewer, &q.user_ids)?;
    let org = &scope.org;
    let internal = ApiError::internal;
    let tz = period::tz_of(org);
    let (start, _) = period::day_bounds(q.from, &tz);
    let (_, end) = period::day_bounds(q.to, &tz);
    let clients = client_names(conn, org.id).map_err(internal)?;

    let mut items = Vec::new();
    let (mut needs_review, mut running) = (0, 0);
    for (user_id, _) in &who {
        let views: Vec<EntryView> =
            entries::list_range(conn, org.id, *user_id, start, end, now).map_err(internal)?;
        let tags = tags_in_range(conn, org.id, *user_id, start, end).map_err(internal)?;
        for v in views {
            let e = &v.entry;
            let entry_tags = tags.get(&e.id).cloned().unwrap_or_default();
            let client = v
                .project
                .as_ref()
                .and_then(|p| p.client_id)
                .and_then(|id| clients.get(&id).map(|n| (id, n.clone())));
            let f = &q.filter;
            if f.project.is_some_and(|p| e.project_id != Some(p))
                || f.client
                    .is_some_and(|c| client.as_ref().map(|x| x.0) != Some(c))
                || f.tag.is_some_and(|t| !entry_tags.iter().any(|x| x.0 == t))
            {
                continue;
            }
            if e.status == Status::NeedsReview {
                needs_review += 1;
            }
            if e.end.is_none() {
                // Not in the sums yet, as everywhere else.
                running += 1;
                continue;
            }
            items.push(Item {
                user_id: *user_id,
                date: period::local_date(e.start, &tz),
                project: v.project.as_ref().map(|p| (p.id, p.name.clone())),
                client,
                tags: entry_tags,
                seconds: v.net_s,
                counts: e.project_id.is_some()
                    && v.project.as_ref().is_some_and(|p| p.counts_toward_target),
            });
        }
    }

    // The rows: (sort key, label, key) → sums.
    let names: HashMap<i64, String> = who.iter().cloned().collect();
    let none = |key: &'static str| (None::<i64>, tl(lang, key).to_string());
    let mut rows: BTreeMap<(String, Option<i64>), ReportRow> = BTreeMap::new();
    let (mut total_s, mut counted_s) = (0, 0);
    for it in &items {
        total_s += it.seconds;
        if it.counts {
            counted_s += it.seconds;
        }
        let groups: Vec<(Option<i64>, String, String)> = match q.group_by {
            GroupBy::Project => vec![match &it.project {
                Some((id, name)) => (Some(*id), name.clone(), name.clone()),
                None => {
                    let (id, label) = none("reports.no_project");
                    (id, label, String::new())
                }
            }],
            GroupBy::Client => vec![match &it.client {
                Some((id, name)) => (Some(*id), name.clone(), name.clone()),
                None => {
                    let (id, label) = none("reports.no_client");
                    (id, label, String::new())
                }
            }],
            GroupBy::Tag if it.tags.is_empty() => {
                let (id, label) = none("reports.no_tag");
                vec![(id, label, String::new())]
            }
            // Filtered by a tag: only that tag's row (the entries' other
            // tags would show hours the filter did not ask for).
            GroupBy::Tag => it
                .tags
                .iter()
                .filter(|(id, _)| q.filter.tag.is_none_or(|t| t == *id))
                .map(|(id, name)| (Some(*id), name.clone(), name.clone()))
                .collect(),
            GroupBy::Person => {
                let name = names.get(&it.user_id).cloned().unwrap_or_default();
                vec![(Some(it.user_id), name.clone(), name)]
            }
            GroupBy::Day => vec![(None, day_text(lang, it.date), it.date.to_string())],
            GroupBy::Week => {
                let w = period::iso_week(it.date);
                vec![(None, week_label(lang, w), w.to_string())]
            }
        };
        for (id, label, key) in groups {
            // Days and weeks sort by their ISO key; the rest is sorted below.
            let slot_key = if q.group_by.chronological() {
                (key.clone(), None)
            } else {
                (label.clone(), id)
            };
            let row = rows.entry(slot_key).or_insert_with(|| ReportRow {
                label,
                key,
                seconds: 0,
                counted_s: 0,
            });
            row.seconds += it.seconds;
            if it.counts {
                row.counted_s += it.seconds;
            }
        }
    }
    let mut rows: Vec<ReportRow> = rows.into_values().collect();
    if !q.group_by.chronological() {
        // Most hours first; "no project" and the like last among equals.
        rows.sort_by(|a, b| {
            b.seconds
                .cmp(&a.seconds)
                .then_with(|| a.key.is_empty().cmp(&b.key.is_empty()))
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
    }

    // The filters in words.
    let mut filters = Vec::new();
    if let Some(p) = q.filter.project {
        let name = crate::projects::get(conn, org.id, p)
            .map_err(internal)?
            .map(|p| p.name)
            .unwrap_or_else(|| format!("#{p}"));
        filters.push(tlf(lang, "reports.filter_project", &[("name", &name)]));
    }
    if let Some(c) = q.filter.client {
        let name = name_of(conn, "clients", org.id, c)
            .map_err(internal)?
            .unwrap_or_else(|| format!("#{c}"));
        filters.push(tlf(lang, "reports.filter_client", &[("name", &name)]));
    }
    if let Some(t) = q.filter.tag {
        let name = name_of(conn, "tags", org.id, t)
            .map_err(internal)?
            .unwrap_or_else(|| format!("#{t}"));
        filters.push(tlf(lang, "reports.filter_tag", &[("name", &name)]));
    }

    Ok(Report {
        title: tl(lang, "reports.file_title").to_string(),
        from: q.from,
        to: q.to,
        group_by: q.group_by,
        people: who.into_iter().map(|(_, n)| n).collect(),
        rows,
        total_s,
        counted_s,
        filters,
        needs_review,
        running,
        generated_at: now.to_zoned_datetime(tz),
        lang,
    })
}

/// `Uke 50, 2026` / `Week 50, 2026`.
fn week_label(lang: Lang, w: IsoWeek) -> String {
    tlf(
        lang,
        "reports.week_label",
        &[
            ("week", &w.week().to_string()),
            ("year", &w.year().to_string()),
        ],
    )
}

// ---------------------------------------------------------------------------
// The files' lines (Word and PDF share them)
// ---------------------------------------------------------------------------

/// What a line of the report's table is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableLine {
    Head,
    Row,
    Sum,
}

/// The lines under the title: who, the period, the grouping, the filters
/// and when it was made.
pub fn head_lines(r: &Report) -> Vec<String> {
    let lang = r.lang;
    let mut out = vec![
        tlf(
            lang,
            if r.people.len() == 1 {
                "reports.file_person"
            } else {
                "reports.file_people"
            },
            &[("names", &r.people.join(", "))],
        ),
        tlf(
            lang,
            "reports.file_period",
            &[
                ("from", &date_text(lang, r.from)),
                ("to", &date_text(lang, r.to)),
            ],
        ),
        tlf(
            lang,
            "reports.file_grouped",
            &[("group", tl(lang, r.group_by.label_key()))],
        ),
    ];
    out.extend(r.filters.iter().cloned());
    out.push(tlf(
        lang,
        "reports.file_made",
        &[("when", &made_text(lang, &r.generated_at))],
    ));
    out
}

/// The draft lines (red): entries that need a look, entries still running.
pub fn draft_lines(r: &Report) -> Vec<String> {
    let n = |x: usize| i64::try_from(x).unwrap_or(i64::MAX);
    let mut out = Vec::new();
    if r.needs_review > 0 {
        out.push(i18n::tn_in(
            r.lang,
            "reports.draft_review",
            n(r.needs_review),
        ));
    }
    if r.running > 0 {
        out.push(i18n::tn_in(r.lang, "reports.draft_running", n(r.running)));
    }
    out
}

/// The table: the head, a line per row and the sum of the entries.
pub fn table_lines(r: &Report) -> Vec<([String; 3], TableLine)> {
    let lang = r.lang;
    let mut out = vec![(
        [
            tl(lang, r.group_by.label_key()).to_string(),
            tl(lang, "reports.col_hours").to_string(),
            tl(lang, "reports.col_counted").to_string(),
        ],
        TableLine::Head,
    )];
    for row in &r.rows {
        out.push((
            [
                row.label.clone(),
                hours_in(lang, row.seconds),
                hours_in(lang, row.counted_s),
            ],
            TableLine::Row,
        ));
    }
    out.push((
        [
            tl(lang, "reports.total").to_string(),
            hours_in(lang, r.total_s),
            hours_in(lang, r.counted_s),
        ],
        TableLine::Sum,
    ));
    out
}

/// The notes under the table.
pub fn notes(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if r.group_by == GroupBy::Tag {
        out.push(tl(r.lang, "reports.note_tags").to_string());
    }
    out.push(tl(r.lang, "reports.note_seconds").to_string());
    out
}

/// Hours with two decimals as the language writes them: `7,50` / `7.50`.
pub fn hours_in(lang: Lang, seconds: i64) -> String {
    let nb = period::fmt_hours(seconds);
    if lang == Lang::NB {
        nb
    } else {
        nb.replace(',', ".")
    }
}

// ---------------------------------------------------------------------------
// The page and the files
// ---------------------------------------------------------------------------

/// The routes of the reports.
pub fn router() -> Router<Core> {
    Router::new()
        .route("/reports", on_get(page))
        .route("/reports.csv", on_get(download))
        .route("/reports.pdf", on_get(download))
        .route("/reports.docx", on_get(download))
}

/// A file format of an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Docx,
    Pdf,
    Csv,
}

impl Format {
    /// The value in `exports.format`, and the file name's extension.
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Docx => "docx",
            Format::Pdf => "pdf",
            Format::Csv => "csv",
        }
    }

    /// The format of a download path: its extension (`/reports.pdf`).
    pub fn of_path(path: &str) -> Option<Format> {
        match path.rsplit_once('.')?.1 {
            "docx" => Some(Format::Docx),
            "pdf" => Some(Format::Pdf),
            "csv" => Some(Format::Csv),
            _ => None,
        }
    }

    /// The media type.
    pub fn media_type(self) -> &'static str {
        match self {
            Format::Docx => timesheet::pages::DOCX_TYPE,
            Format::Pdf => "application/pdf",
            Format::Csv => "text/csv; charset=utf-8",
        }
    }
}

/// A file handed out: the headers that make the browser save it.
pub fn file_response(format: Format, name: &str, bytes: Vec<u8>) -> ApiResult<Response> {
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .map_err(ApiError::internal)?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(format.media_type()),
            ),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        bytes,
    )
        .into_response())
}

/// Writes an export to `exports` and the audit log, at `now`. `person` is
/// the one person the file is about, `None` for several.
#[allow(clippy::too_many_arguments)]
pub fn log_export(
    conn: &Connection,
    now: Timestamp,
    viewer: i64,
    org_id: i64,
    person: Option<i64>,
    kind: &str,
    format: Format,
    (from, to): (civil::Date, civil::Date),
    needs_review: usize,
    extra: serde_json::Value,
) -> rusqlite::Result<()> {
    // The file is about a person of the organisation it is filed under.
    if let Some(p) = person
        && !org::is_member_of(conn, p, org_id)?
    {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    write(conn, || {
        conn.execute(
            "INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format,
                                  period_from, period_to, needs_review_count, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                org_id,
                person,
                viewer,
                kind,
                format.as_str(),
                from.to_string(),
                to.to_string(),
                i64::try_from(needs_review).unwrap_or(i64::MAX),
                ts(now),
            ],
        )?;
        let id = conn.last_insert_rowid();
        let mut after = json!({
            "kind": kind,
            "format": format.as_str(),
            "from": from.to_string(),
            "to": to.to_string(),
            "needs_review": needs_review,
        });
        if let (Some(a), Some(b)) = (after.as_object_mut(), extra.as_object()) {
            a.extend(b.clone());
        }
        record_at(
            conn,
            org_id,
            now,
            Actor::User(viewer),
            person,
            Subject::Export(id),
            "export",
            None,
            Some(&after),
        )?;
        Ok(())
    })
}

fn query_value(uri: &Uri, key: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .last()
        .filter(|v| !v.trim().is_empty())
}

/// An id in the query: `None` when absent, an error when not a number.
fn id_param(uri: &Uri, key: &str) -> Result<Option<i64>, &'static str> {
    match query_value(uri, key) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| "reports.err_filter"),
    }
}

/// Who the report is about, as asked: the viewer, one person, or everyone
/// the viewer may see (`all`). `None` when the value is not understood.
enum Who {
    Me,
    One(i64),
    All,
}

fn who_param(uri: &Uri) -> Option<Who> {
    match query_value(uri, "user") {
        None => Some(Who::Me),
        Some(v) if v.trim() == "all" => Some(Who::All),
        Some(v) => v.trim().parse::<i64>().ok().map(Who::One),
    }
}

/// What the query asks for. The period works as on the timesheet (`from`
/// and `to`, else `preset=month`, else this week). The error is a catalog
/// key.
struct Asked {
    from: civil::Date,
    to: civil::Date,
    group_by: GroupBy,
    filter: Filter,
    who: Who,
}

fn parse_day(s: &str) -> Option<civil::Date> {
    period::parse_local(s.trim(), "00:00", &jiff::tz::TimeZone::UTC)
        .ok()
        .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::UTC).date())
}

fn this_week(today: civil::Date) -> (civil::Date, civil::Date) {
    let days = period::iso_week(today).days();
    (days[0], days[6])
}

fn asked(uri: &Uri, today: civil::Date) -> Result<Asked, &'static str> {
    let (from, to) = match (query_value(uri, "from"), query_value(uri, "to")) {
        (None, None) => match query_value(uri, "preset").as_deref() {
            Some("month") => (today.first_of_month(), today.last_of_month()),
            _ => this_week(today),
        },
        (Some(f), Some(t)) => {
            let from = parse_day(&f).ok_or("reports.err_date")?;
            let to = parse_day(&t).ok_or("reports.err_date")?;
            check_period(from, to).map_err(|e| match e {
                PeriodError::Reversed => "reports.err_reversed",
                PeriodError::TooLong => "reports.err_too_long",
            })?;
            (from, to)
        }
        _ => return Err("reports.err_date"),
    };
    let group_by = match query_value(uri, "group") {
        None => GroupBy::Project,
        Some(g) => GroupBy::parse(g.trim()).ok_or("reports.err_group")?,
    };
    let filter = Filter {
        project: id_param(uri, "project")?,
        client: id_param(uri, "client")?,
        tag: id_param(uri, "tag")?,
    };
    let who = who_param(uri).ok_or("reports.err_person")?;
    Ok(Asked {
        from,
        to,
        group_by,
        filter,
        who,
    })
}

/// The message for a file that can not be made: the page's message without
/// "showing this week instead".
fn file_message(key: &'static str) -> &'static str {
    match key {
        "reports.err_date" => "reports.file_err_date",
        "reports.err_reversed" => "reports.file_err_reversed",
        "reports.err_too_long" => "reports.file_err_too_long",
        "reports.err_group" => "reports.file_err_group",
        "reports.err_filter" => "reports.file_err_filter",
        other => other,
    }
}

/// The ids of the people asked for. `All` is everyone in the organisation
/// for a viewer who sees others, and "not found" for anyone else. A viewer
/// in an organisation that is not their own is not a person there, so `Me`
/// means everyone, as `All` does.
fn user_ids(
    conn: &Connection,
    viewer: &CurrentUser,
    scope: &OrgScope,
    who: &Who,
) -> Result<Vec<i64>, ApiError> {
    match who {
        Who::Me if !scope.foreign => Ok(vec![viewer.id]),
        Who::One(id) => Ok(vec![*id]),
        Who::Me | Who::All => {
            if !access::sees_others(scope) {
                return Err(ApiError::NotFound);
            }
            org::ensure_members(conn).map_err(ApiError::internal)?;
            Ok(org::members(conn, scope.id())
                .map_err(ApiError::internal)?
                .into_iter()
                .map(|m| m.user_id)
                .collect())
        }
    }
}

/// One choice in a list on the page.
pub struct Choice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// One row on the page.
pub struct RowView {
    pub label: String,
    pub hours: String,
    pub counted: String,
}

#[derive(Template)]
#[template(path = "reports.html")]
struct ReportsPage {
    ctx: PageCtx,
    error: String,
    from: String,
    to: String,
    period_label: String,
    groups: Vec<Choice>,
    people: Vec<Choice>,
    projects: Vec<Choice>,
    clients: Vec<Choice>,
    tags: Vec<Choice>,
    group_label: String,
    rows: Vec<RowView>,
    total: String,
    counted: String,
    notes: Vec<String>,
    people_line: String,
    filters: Vec<String>,
    needs_review: usize,
    running: usize,
    /// The query of the shown report, for the download links.
    query: String,
}

#[derive(Template)]
#[template(path = "reports_confirm.html")]
struct ConfirmPage {
    ctx: PageCtx,
    period_label: String,
    needs_review: usize,
    running: usize,
    back_href: String,
    download_href: String,
    review_href: String,
}

/// A list of the organisation's (id, name) in `table` for a filter.
fn choices(
    conn: &Connection,
    sql: &str,
    org_id: i64,
    selected: Option<i64>,
) -> rusqlite::Result<Vec<Choice>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![org_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name) = row?;
        out.push(Choice {
            value: id.to_string(),
            label: name,
            selected: selected == Some(id),
        });
    }
    out.sort_by_cached_key(|c| c.label.to_lowercase());
    Ok(out)
}

/// The query string of a report, for its links (only ids and dates).
fn query_string(a: &Asked) -> String {
    let mut q = format!("from={}&to={}&group={}", a.from, a.to, a.group_by.as_str());
    match a.who {
        Who::Me => {}
        Who::One(id) => q.push_str(&format!("&user={id}")),
        Who::All => q.push_str("&user=all"),
    }
    for (k, v) in [
        ("project", a.filter.project),
        ("client", a.filter.client),
        ("tag", a.filter.tag),
    ] {
        if let Some(v) = v {
            q.push_str(&format!("&{k}={v}"));
        }
    }
    q
}

fn period_label(lang: Lang, from: civil::Date, to: civil::Date) -> String {
    format!(
        "{}\u{2013}{}",
        i18n::fmt_date_in(lang, from),
        i18n::fmt_date_in(lang, to)
    )
}

async fn page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    uri: Uri,
) -> ApiResult<impl IntoResponse> {
    let now = puffin.clock.now();
    let lang = i18n::current();
    let today = period::local_date(now, &period::tz_of(&scope.org));
    let (asked, error) = match asked(&uri, today) {
        Ok(a) => (a, String::new()),
        Err(key) => {
            // A person value that is not understood is "not found", as on
            // the other pages; anything else shows this week by project.
            if key == "reports.err_person" {
                return Err(ApiError::NotFound);
            }
            let (from, to) = this_week(today);
            (
                Asked {
                    from,
                    to,
                    group_by: GroupBy::Project,
                    filter: Filter::default(),
                    who: Who::Me,
                },
                i18n::t(key).to_string(),
            )
        }
    };
    let (viewer, scope2) = (user.clone(), scope.clone());
    let mut a = asked;
    // An administrator in an organisation not their own is not one of its
    // people: the default is everyone there.
    if scope.foreign && matches!(a.who, Who::Me) {
        a.who = Who::All;
    }
    let query = query_string(&a);
    let (report, people, projects, clients, tags) = core
        .with_conn(move |c| {
            let org2 = &scope2.org;
            let ids = match user_ids(c, &viewer, &scope2, &a.who) {
                Ok(ids) => ids,
                Err(e) => return Ok(Err(e)),
            };
            let q = Query {
                user_ids: ids,
                from: a.from,
                to: a.to,
                group_by: a.group_by,
                filter: a.filter,
            };
            let report = match build(c, &scope2, &viewer, &q, now, lang) {
                Ok(r) => r,
                Err(e) => return Ok(Err(e)),
            };
            let sees = access::sees_others(&scope2);
            let mut people = Vec::new();
            if sees {
                org::ensure_members(c)?;
                if !scope2.foreign {
                    people.push(Choice {
                        value: String::new(),
                        label: i18n::t("reports.person_me").to_string(),
                        selected: matches!(a.who, Who::Me),
                    });
                }
                for m in org::members(c, org2.id)? {
                    if m.user_id == viewer.id {
                        continue;
                    }
                    people.push(Choice {
                        value: m.user_id.to_string(),
                        selected: matches!(a.who, Who::One(id) if id == m.user_id),
                        label: m.display_name,
                    });
                }
                people.push(Choice {
                    value: "all".to_string(),
                    label: i18n::t("reports.person_all").to_string(),
                    selected: matches!(a.who, Who::All),
                });
            }
            let projects = choices(
                c,
                "SELECT id, name FROM projects WHERE org_id = ?1",
                org2.id,
                a.filter.project,
            )?;
            let clients = choices(
                c,
                "SELECT id, name FROM clients WHERE org_id = ?1",
                org2.id,
                a.filter.client,
            )?;
            let tags = choices(
                c,
                "SELECT id, name FROM tags WHERE org_id = ?1",
                org2.id,
                a.filter.tag,
            )?;
            Ok(Ok((report, people, projects, clients, tags)))
        })
        .await??;
    let groups = GroupBy::ALL
        .iter()
        .map(|g| Choice {
            value: g.as_str().to_string(),
            label: i18n::t(g.label_key()).to_string(),
            selected: *g == report.group_by,
        })
        .collect();
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("reports.title"),
        "reports",
        "",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(ReportsPage {
            ctx,
            error,
            from: report.from.to_string(),
            to: report.to.to_string(),
            period_label: period_label(lang, report.from, report.to),
            groups,
            people,
            projects,
            clients,
            tags,
            group_label: i18n::t(report.group_by.label_key()).to_string(),
            rows: report
                .rows
                .iter()
                .map(|r| RowView {
                    label: r.label.clone(),
                    hours: hours_in(lang, r.seconds),
                    counted: hours_in(lang, r.counted_s),
                })
                .collect(),
            total: hours_in(lang, report.total_s),
            counted: hours_in(lang, report.counted_s),
            notes: notes(&report),
            people_line: head_lines(&report).into_iter().next().unwrap_or_default(),
            filters: report.filters.clone(),
            needs_review: report.needs_review,
            running: report.running,
            query,
        }),
    ))
}

/// The file name: `rapport-<person or alle>-<from>-<to>.<ext>`.
fn file_name(r: &Report, single: bool, format: Format) -> String {
    let who = if single {
        timesheet::slug(r.people.first().map_or("", String::as_str))
    } else {
        tl(r.lang, "reports.file_everyone").to_string()
    };
    let base = tl(r.lang, "reports.file_prefix");
    format!("{base}-{who}-{}-{}.{}", r.from, r.to, format.as_str())
}

async fn download(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    method: Method,
    uri: Uri,
) -> ApiResult<Response> {
    let format = Format::of_path(uri.path()).ok_or(ApiError::NotFound)?;
    let now = puffin.clock.now();
    let lang = i18n::current();
    let today = period::local_date(now, &period::tz_of(&scope.org));
    let mut a = asked(&uri, today).map_err(|key| {
        if key == "reports.err_person" {
            ApiError::NotFound
        } else {
            ApiError::bad_request(i18n::t(file_message(key)))
        }
    })?;
    // As on the page: in an organisation that is not their own, an
    // administrator's default is everyone there.
    if scope.foreign && matches!(a.who, Who::Me) {
        a.who = Who::All;
    }
    let query = query_string(&a);
    let (viewer, scope2) = (user.clone(), scope.clone());
    let (report, ids) = core
        .with_conn(move |c| {
            let ids = match user_ids(c, &viewer, &scope2, &a.who) {
                Ok(ids) => ids,
                Err(e) => return Ok(Err(e)),
            };
            let q = Query {
                user_ids: ids.clone(),
                from: a.from,
                to: a.to,
                group_by: a.group_by,
                filter: a.filter,
            };
            Ok(build(c, &scope2, &viewer, &q, now, lang).map(|r| (r, ids)))
        })
        .await??;

    if report.is_draft() && query_value(&uri, "confirm").is_none_or(|v| v.trim() != "1") {
        let (ctx, jar) = PageCtx::build(
            &core,
            Some(&user),
            &jar,
            i18n::t("reports.confirm_title"),
            "reports",
            "",
        )
        .await;
        let page = ConfirmPage {
            ctx,
            period_label: period_label(lang, report.from, report.to),
            needs_review: report.needs_review,
            running: report.running,
            back_href: format!("/reports?{query}"),
            download_href: format!("/reports.{}?{query}&confirm=1", format.as_str()),
            review_href: "/review".to_string(),
        };
        return Ok((jar, HtmlTemplate(page)).into_response());
    }

    let bytes = match format {
        Format::Csv => csv::report_csv(&report, Dialect::for_lang(lang)).into_bytes(),
        Format::Pdf => pdf::render(
            &pdf::layout_report(&report),
            &pdf::DocInfo {
                title: report.title.clone(),
                lang,
            },
        ),
        Format::Docx => docx::report(&report),
    };
    let single = ids.len() == 1;
    let name = file_name(&report, single, format);
    if method != Method::HEAD {
        let person = single.then(|| ids[0]);
        let (viewer, org_id) = (user.id, scope.id());
        let period = (report.from, report.to);
        let needs_review = report.needs_review;
        let extra = json!({
            "group": report.group_by.as_str(),
            "people": ids.len(),
            "running": report.running,
        });
        core.with_conn(move |c| {
            log_export(
                c,
                now,
                viewer,
                org_id,
                person,
                "report",
                format,
                period,
                needs_review,
                extra,
            )
        })
        .await?;
    }
    file_response(format, &name, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_names_round_trip() {
        for g in GroupBy::ALL {
            assert_eq!(GroupBy::parse(g.as_str()), Some(g));
        }
        assert_eq!(GroupBy::parse("nope"), None);
    }

    #[test]
    fn hours_follow_the_language() {
        assert_eq!(hours_in(Lang::NB, 27_000), "7,50");
        assert_eq!(hours_in(Lang::EN, 27_000), "7.50");
    }

    #[test]
    fn the_query_keeps_only_ids_and_dates() {
        let a = Asked {
            from: civil::date(2026, 12, 7),
            to: civil::date(2026, 12, 13),
            group_by: GroupBy::Tag,
            filter: Filter {
                project: Some(3),
                client: None,
                tag: Some(9),
            },
            who: Who::All,
        };
        assert_eq!(
            query_string(&a),
            "from=2026-12-07&to=2026-12-13&group=tag&user=all&project=3&tag=9"
        );
    }
}
