//! The import pages (`/settings/import`, administrators): upload the
//! export, link its members to people and see what the import would do,
//! import, and read the report.
//!
//! The uploaded export is read at once and kept in memory only
//! ([`super::Pending`]), for the person who uploaded it, for
//! [`super::PENDING_MINUTES`] minutes. The import runs only from the summary
//! page, with the mapping the summary was made with.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get as on_get, post};
use axum::{Extension, Router};
use axum_extra::extract::cookie::SignedCookieJar;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use vole_kit::auth::CurrentUser;
use vole_kit::http::{ApiError, ApiResult, HtmlTemplate};
use vole_kit::i18n::{self, Tr as _};
use vole_kit::page::{PageCtx, SettingsTab, TabAccess, flash};
use vole_kit::state::Core;

use super::{
    Bundle, ImportError, ImportReport, ImportRun, MAX_UPLOAD_BYTES, Mapping, Upload,
    member_summaries, solidtime,
};
use crate::Puffin;
use crate::audit::Actor;
use crate::org;
use crate::period;
use crate::scope::OrgScope;

/// The settings tab "Import". Editors see it; the pages are for the
/// administrators of the organisation and refuse everyone else.
pub const TAB: SettingsTab = SettingsTab {
    id: "import",
    href: "/settings/import",
    label: "import.title",
    icon: "upload",
    access: TabAccess::Editors,
};

/// The routes of the import pages. The upload may be up to
/// [`MAX_UPLOAD_BYTES`] (with room for the form around the file).
pub fn router() -> Router<Core> {
    Router::new()
        .route(
            "/settings/import",
            on_get(upload_page)
                .post(upload)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 64 * 1024)),
        )
        .route("/settings/import/{id}", on_get(map_page).post(check))
        .route("/settings/import/{id}/apply", post(apply))
        .route("/settings/import/run/{run}", on_get(run_page))
}

/// The person an import may link members to, when it is only the importer:
/// an administrator of the organisation who is not the instance
/// administrator may import time for the others only when the organisation
/// lets administrators see everyone's time ("administrators see all").
/// `None`: anyone in the organisation can be linked.
fn own_only(
    conn: &rusqlite::Connection,
    is_admin: bool,
    user_id: i64,
    org_id: i64,
) -> rusqlite::Result<Option<i64>> {
    if is_admin {
        return Ok(None);
    }
    Ok((!org::org(conn, org_id)?.admin_sees_all).then_some(user_id))
}

/// The text for an error, in the page's language.
fn error_text(e: &ImportError) -> String {
    match e {
        ImportError::NotZip => i18n::t("import.err_not_zip").to_string(),
        ImportError::TooBig => i18n::t("import.err_too_big").to_string(),
        ImportError::TooManyFiles => i18n::t("import.err_too_many").to_string(),
        ImportError::TooManyRows(file) => i18n::tf(
            "import.err_too_many_rows",
            &[("file", file), ("rows", &solidtime::MAX_ROWS.to_string())],
        ),
        ImportError::TooManyColumns(file) => {
            i18n::tf("import.err_too_many_columns", &[("file", file)])
        }
        ImportError::UnsafeName(name) => i18n::tf("import.err_unsafe_name", &[("name", name)]),
        ImportError::DuplicateFile(file) => i18n::tf("import.err_duplicate", &[("file", file)]),
        ImportError::MissingFile(file) => i18n::tf("import.err_missing_file", &[("file", file)]),
        ImportError::MissingColumn(file, column) => i18n::tf(
            "import.err_missing_column",
            &[("file", file), ("column", column)],
        ),
        ImportError::NotUtf8(file) => i18n::tf("import.err_not_utf8", &[("file", file)]),
        ImportError::BadCsv { file, line } => i18n::tf(
            "import.err_bad_csv",
            &[("file", file), ("line", &line.to_string())],
        ),
        ImportError::BadValue { file, line, column } => i18n::tf(
            "import.err_bad_value",
            &[
                ("file", file),
                ("line", &line.to_string()),
                ("column", column),
            ],
        ),
        ImportError::TooManyTags { file, line } => i18n::tf(
            "import.err_too_many_tags",
            &[
                ("file", file),
                ("line", &line.to_string()),
                ("max", &solidtime::MAX_TAGS.to_string()),
            ],
        ),
        ImportError::UnknownPerson(_) => i18n::t("import.err_unknown_person").to_string(),
        ImportError::Db(_) => i18n::t("import.err_db").to_string(),
    }
}

/// `t` in the organisation's zone as `YYYY-MM-DD HH:MM`.
fn local_time(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

async fn time_zone(core: &Core) -> ApiResult<TimeZone> {
    let name = core.with_conn(|c| org::timezone(c)).await?;
    Ok(period::tz_from_name(&name))
}

// ---------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------

/// An earlier import in the list.
pub struct RunRow {
    pub href: String,
    pub at: String,
    pub done: bool,
    pub created: usize,
    pub updated: usize,
}

#[derive(Template)]
#[template(path = "import_upload.html")]
struct UploadPage {
    ctx: PageCtx,
    error: String,
    runs: Vec<RunRow>,
    max_mb: usize,
}

async fn render_upload(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    error: String,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<UploadPage>)> {
    let tz = time_zone(core).await?;
    let runs = core
        .with_conn(move |c| super::recent_runs(c, org_id, 10))
        .await?
        .into_iter()
        .map(|r| RunRow {
            href: format!("/settings/import/run/{}", r.id),
            at: local_time(r.at, &tz),
            done: r.done,
            created: r.report.as_ref().map_or(0, |x| x.created.entries),
            updated: r.report.as_ref().map_or(0, |x| x.updated.entries),
        })
        .collect();
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("import.title"),
        "settings",
        "import",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(UploadPage {
            ctx,
            error,
            runs,
            max_mb: MAX_UPLOAD_BYTES / (1024 * 1024),
        }),
    ))
}

async fn upload_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
) -> ApiResult<impl IntoResponse> {
    scope.require_org_admin()?;
    render_upload(&core, &user, scope.id(), &jar, String::new()).await
}

async fn upload_error(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    status: StatusCode,
    error: String,
) -> ApiResult<Response> {
    let page = render_upload(core, user, org_id, jar, error).await?;
    Ok((status, page).into_response())
}

/// Reads the uploaded export and keeps it for the mapping page.
async fn upload(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    mut form: Multipart,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    // One upload is received and read at a time (memory stays bounded).
    let Some(_reading) = puffin.imports.reading() else {
        let text = i18n::t("import.err_busy").to_string();
        return upload_error(
            &core,
            &user,
            org_id,
            &jar,
            StatusCode::SERVICE_UNAVAILABLE,
            text,
        )
        .await;
    };
    let mut file: Option<(String, Bytes)> = None;
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => {
                let status = e.status();
                let text = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    i18n::tf(
                        "import.err_upload_too_big",
                        &[("mb", &(MAX_UPLOAD_BYTES / (1024 * 1024)).to_string())],
                    )
                } else {
                    i18n::t("import.err_upload").to_string()
                };
                return upload_error(&core, &user, org_id, &jar, status, text).await;
            }
        };
        if field.name() != Some("file") {
            continue;
        }
        let name = field.file_name().unwrap_or("").to_string();
        match field.bytes().await {
            Ok(bytes) => file = Some((name, bytes)),
            Err(e) => {
                let status = e.status();
                let text = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    i18n::tf(
                        "import.err_upload_too_big",
                        &[("mb", &(MAX_UPLOAD_BYTES / (1024 * 1024)).to_string())],
                    )
                } else {
                    i18n::t("import.err_upload").to_string()
                };
                return upload_error(&core, &user, org_id, &jar, status, text).await;
            }
        }
    }
    let Some((name, bytes)) = file.filter(|(_, b)| !b.is_empty()) else {
        let text = i18n::t("import.err_no_file").to_string();
        return upload_error(
            &core,
            &user,
            org_id,
            &jar,
            StatusCode::UNPROCESSABLE_ENTITY,
            text,
        )
        .await;
    };
    let parsed = tokio::task::spawn_blocking(move || solidtime::parse(&bytes))
        .await
        .map_err(ApiError::internal)?;
    match parsed {
        Ok(bundle) => match puffin
            .imports
            .put(user.id, org_id, puffin.clock.now(), &name, bundle)
        {
            Some(id) => Ok(Redirect::to(&format!("/settings/import/{id}")).into_response()),
            None => {
                let text = i18n::t("import.err_busy").to_string();
                upload_error(
                    &core,
                    &user,
                    org_id,
                    &jar,
                    StatusCode::SERVICE_UNAVAILABLE,
                    text,
                )
                .await
            }
        },
        Err(e) => {
            let text = error_text(&e);
            upload_error(
                &core,
                &user,
                org_id,
                &jar,
                StatusCode::UNPROCESSABLE_ENTITY,
                text,
            )
            .await
        }
    }
}

// ---------------------------------------------------------------------------
// Mapping and summary
// ---------------------------------------------------------------------------

/// A person one can link a member to.
pub struct PersonChoice {
    pub id: String,
    pub name: String,
    pub selected: bool,
}

/// A solidtime member on the mapping page.
pub struct MemberRow {
    pub field: String,
    pub name: String,
    pub email: String,
    pub entries: usize,
    /// First and last day with an entry (`YYYY-MM-DD`), empty without any.
    pub first: String,
    pub last: String,
    pub skip_selected: bool,
    pub people: Vec<PersonChoice>,
}

/// One line of a report: what, and how many.
pub struct ReportLine {
    pub label: String,
    pub n: usize,
}

#[derive(Template)]
#[template(path = "import_map.html")]
struct MapPage {
    ctx: PageCtx,
    id: String,
    file_name: String,
    version: String,
    version_known: bool,
    imported_before: String,
    totals: Vec<ReportLine>,
    members: Vec<MemberRow>,
    error: String,
    /// Said above the summary (the selects were changed after the last one).
    notice: String,
    /// The summary before the import; empty until the mapping is checked.
    preview: Vec<ReportLine>,
    checked: bool,
}

/// The form field of a member.
fn member_field(id: &str) -> String {
    format!("m-{id}")
}

/// The lines of a report: what was made, linked and changed, then every
/// reason an entry was skipped that occurred.
pub fn report_lines(r: &ImportReport) -> Vec<ReportLine> {
    let line = |key: &'static str, n: usize| ReportLine {
        label: i18n::t(key).to_string(),
        n,
    };
    let mut lines = vec![
        line("import.r_entries_created", r.created.entries),
        line("import.r_entries_updated", r.updated.entries),
        line("import.r_entries_unchanged", r.unchanged),
        line("import.r_projects_created", r.created.projects),
        line("import.r_projects_matched", r.matched.projects),
        line("import.r_clients_created", r.created.clients),
        line("import.r_clients_matched", r.matched.clients),
        line("import.r_tags_created", r.created.tags),
        line("import.r_tags_matched", r.matched.tags),
        line("import.r_tasks_created", r.created.tasks),
        line("import.r_tasks_matched", r.matched.tasks),
    ];
    let optional = [
        ("import.r_flagged_overlap", r.flagged_overlap),
        ("import.r_skipped_edited", r.skipped_edited),
        ("import.r_skipped_deleted", r.skipped_deleted),
        ("import.r_skipped_running", r.skipped_running),
        ("import.r_skipped_unmapped", r.skipped_unmapped),
        ("import.r_skipped_breaks", r.skipped_breaks),
        ("import.r_skipped_invalid", r.skipped_invalid),
        ("import.r_skipped_future", r.skipped_future),
        ("import.r_skipped_other_person", r.skipped_other_person),
        ("import.r_skipped_names", r.skipped_names),
        ("import.r_skipped_deleted_items", r.skipped_deleted_items),
    ];
    lines.extend(
        optional
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(key, n)| line(key, n)),
    );
    lines
}

fn totals(bundle: &Bundle) -> Vec<ReportLine> {
    let line = |key: &'static str, n: usize| ReportLine {
        label: i18n::t(key).to_string(),
        n,
    };
    vec![
        line("import.t_members", bundle.members.len()),
        line(
            "import.t_entries",
            bundle.entries.iter().filter(|e| !e.is_break).count(),
        ),
        line("import.t_projects", bundle.projects.len()),
        line("import.t_clients", bundle.clients.len()),
        line("import.t_tags", bundle.tags.len()),
        line("import.t_tasks", bundle.tasks.len()),
    ]
}

#[allow(clippy::too_many_arguments)]
async fn render_map(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    upload: &Upload,
    mapping: &Mapping,
    preview: Option<&ImportReport>,
    error: String,
    notice: String,
) -> ApiResult<(SignedCookieJar, HtmlTemplate<MapPage>)> {
    let tz = time_zone(core).await?;
    let sha = upload.bundle.file_sha256.clone();
    let (is_admin, importer) = (user.is_admin(), user.id);
    let (people, before) = core
        .with_conn(move |c| {
            org::ensure_members(c)?;
            let mut people = org::members(c, org_id)?;
            if let Some(me) = own_only(c, is_admin, importer, org_id)? {
                people.retain(|p| p.user_id == me);
            }
            let before = super::imported_before(c, org_id, &sha)?;
            Ok((people, before))
        })
        .await?;
    let day = |t: Option<Timestamp>| {
        t.map(|t| period::local_date(t, &tz).to_string())
            .unwrap_or_default()
    };
    let members = member_summaries(&upload.bundle)
        .into_iter()
        .map(|m| {
            let chosen = mapping.members.get(&m.id).copied().flatten();
            MemberRow {
                field: member_field(&m.id),
                name: m.name,
                email: m.email,
                entries: m.entries,
                first: day(m.first),
                last: day(m.last),
                skip_selected: chosen.is_none(),
                people: people
                    .iter()
                    .map(|p| PersonChoice {
                        id: p.user_id.to_string(),
                        name: p.display_name.clone(),
                        selected: chosen == Some(p.user_id),
                    })
                    .collect(),
            }
        })
        .collect();
    let (ctx, jar) = PageCtx::build(
        core,
        Some(user),
        jar,
        i18n::t("import.map_title"),
        "settings",
        "import",
    )
    .await;
    Ok((
        jar,
        HtmlTemplate(MapPage {
            ctx,
            id: upload.id.clone(),
            file_name: upload.file_name.clone(),
            version: upload.bundle.version.clone(),
            version_known: upload.bundle.version_known(),
            imported_before: before.map(|t| local_time(t, &tz)).unwrap_or_default(),
            totals: totals(&upload.bundle),
            members,
            error,
            notice,
            checked: preview.is_some(),
            preview: preview.map(report_lines).unwrap_or_default(),
        }),
    ))
}

/// The upload, or the answer for one that is gone (expired, imported, or
/// someone else's): back to the upload page with a message. An upload made
/// in another organisation is "not found", like anything else of another
/// organisation.
fn find_upload(
    puffin: &Puffin,
    user: &CurrentUser,
    scope: &OrgScope,
    jar: SignedCookieJar,
    id: &str,
) -> Result<Upload, Response> {
    match puffin.imports.get(id, user.id, puffin.clock.now()) {
        Some(upload) if upload.org_id != scope.id() => Err(ApiError::NotFound.into_response()),
        Some(upload) => Ok(upload),
        None => {
            let jar = flash(jar, "error", i18n::t("import.gone"));
            Err((jar, Redirect::to("/settings/import")).into_response())
        }
    }
}

async fn map_page(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    let org_id = scope.id();
    let upload = match find_upload(&puffin, &user, &scope, jar.clone(), &id) {
        Ok(u) => u,
        Err(res) => return Ok(res),
    };
    let mapping = match &upload.mapping {
        Some(m) => m.clone(),
        None => {
            let bundle = upload.bundle.clone();
            let (is_admin, importer) = (user.is_admin(), user.id);
            core.with_conn(move |c| {
                let mut m = super::default_mapping(c, org_id, &bundle)?;
                // Suggestions never name somebody the importer may not link.
                if let Some(me) = own_only(c, is_admin, importer, org_id)? {
                    for person in m.members.values_mut() {
                        if *person != Some(me) {
                            *person = None;
                        }
                    }
                }
                Ok(m)
            })
            .await?
        }
    };
    let page = render_map(
        &core,
        &user,
        org_id,
        &jar,
        &upload,
        &mapping,
        None,
        String::new(),
        String::new(),
    )
    .await?;
    Ok(page.into_response())
}

/// The mapping from the form: each member's field is a person's id, or
/// empty to skip the member. A person who is not one of the active people
/// is an error.
fn read_mapping(body: &[u8], bundle: &Bundle, people: &[i64]) -> Result<Mapping, Mapping> {
    let fields: Vec<(String, String)> = url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut ok = true;
    let mut mapping = Mapping {
        organization: super::organization_of(bundle),
        members: Default::default(),
    };
    for m in &bundle.members {
        let field = member_field(&m.id);
        let value = fields
            .iter()
            .rev()
            .find(|(k, _)| *k == field)
            .map(|(_, v)| v.trim())
            .unwrap_or("");
        let person = if value.is_empty() {
            None
        } else {
            match value.parse::<i64>() {
                Ok(id) if people.contains(&id) => Some(id),
                _ => {
                    ok = false;
                    None
                }
            }
        };
        mapping.members.insert(m.id.clone(), person);
    }
    if ok { Ok(mapping) } else { Err(mapping) }
}

/// The active people one can link a member to.
async fn people_ids(core: &Core, org_id: i64) -> ApiResult<Vec<i64>> {
    Ok(core
        .with_conn(move |c| {
            org::ensure_members(c)?;
            org::members(c, org_id)
        })
        .await?
        .into_iter()
        .map(|m| m.user_id)
        .collect())
}

/// Shows what the import would do with `mapping`, and keeps the mapping:
/// the import button imports with exactly this one. `changed`: the selects
/// were changed after the last summary, which the page says.
#[allow(clippy::too_many_arguments)]
async fn summary(
    core: &Core,
    puffin: &Puffin,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    upload: &Upload,
    mapping: Mapping,
    changed: bool,
) -> ApiResult<Response> {
    let now = puffin.clock.now();
    let (bundle, m) = (upload.bundle.clone(), mapping.clone());
    let preview = core
        .with_conn(move |c| Ok(super::preview(c, now, org_id, &bundle, &m)))
        .await?;
    match preview {
        Ok(report) => {
            puffin
                .imports
                .set_mapping(&upload.id, user.id, mapping.clone());
            let notice = if changed {
                i18n::t("import.changed").to_string()
            } else {
                String::new()
            };
            let page = render_map(
                core,
                user,
                org_id,
                jar,
                upload,
                &mapping,
                Some(&report),
                String::new(),
                notice,
            )
            .await?;
            Ok(page.into_response())
        }
        Err(ImportError::Db(e)) => Err(ApiError::internal(e)),
        Err(e) => {
            let text = error_text(&e);
            let page = render_map(
                core,
                user,
                org_id,
                jar,
                upload,
                &mapping,
                None,
                text,
                String::new(),
            )
            .await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
    }
}

/// The mapping in the form, or the page that says a person is not one of
/// the active people.
async fn posted_mapping(
    core: &Core,
    user: &CurrentUser,
    org_id: i64,
    jar: &SignedCookieJar,
    upload: &Upload,
    body: &[u8],
) -> ApiResult<Result<Mapping, Response>> {
    let people = people_ids(core, org_id).await?;
    let (is_admin, importer) = (user.is_admin(), user.id);
    let own = core
        .with_conn(move |c| own_only(c, is_admin, importer, org_id))
        .await?;
    match read_mapping(body, &upload.bundle, &people) {
        Ok(m) => match own {
            // Only the importer may be linked: say so, and import nothing.
            Some(me) if m.members.values().any(|p| p.is_some_and(|p| p != me)) => {
                let text = i18n::t("import.err_only_you").to_string();
                let page = render_map(
                    core,
                    user,
                    org_id,
                    jar,
                    upload,
                    &m,
                    None,
                    text,
                    String::new(),
                )
                .await?;
                Ok(Err((StatusCode::UNPROCESSABLE_ENTITY, page).into_response()))
            }
            _ => Ok(Ok(m)),
        },
        Err(m) => {
            let text = i18n::t("import.err_unknown_person").to_string();
            let page = render_map(
                core,
                user,
                org_id,
                jar,
                upload,
                &m,
                None,
                text,
                String::new(),
            )
            .await?;
            Ok(Err((StatusCode::UNPROCESSABLE_ENTITY, page).into_response()))
        }
    }
}

/// Checks the mapping: shows what the import would do, and the button that
/// imports with exactly this mapping.
async fn check(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let upload = match find_upload(&puffin, &user, &scope, jar.clone(), &id) {
        Ok(u) => u,
        Err(res) => return Ok(res),
    };
    let mapping = match posted_mapping(&core, &user, org_id, &jar, &upload, &body).await? {
        Ok(m) => m,
        Err(res) => return Ok(res),
    };
    summary(&core, &puffin, &user, org_id, &jar, &upload, mapping, false).await
}

/// Imports, once, with the mapping in the form, when it is the one the
/// summary on the page was made with. When the selects were changed after
/// the summary (or there was none), the summary is shown again instead.
async fn apply(
    State(core): State<Core>,
    Extension(puffin): Extension<Puffin>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    crate::access::require_write(&user)?;
    let org_id = scope.id();
    let now = puffin.clock.now();
    let upload = match find_upload(&puffin, &user, &scope, jar.clone(), &id) {
        Ok(u) => u,
        Err(res) => return Ok(res),
    };
    let mapping = match posted_mapping(&core, &user, org_id, &jar, &upload, &body).await? {
        Ok(m) => m,
        Err(res) => return Ok(res),
    };
    if upload.mapping.as_ref() != Some(&mapping) {
        return summary(&core, &puffin, &user, org_id, &jar, &upload, mapping, true).await;
    }
    // Taken out before the import, so a second click cannot import twice.
    if puffin.imports.take(&id, user.id, now).is_none() {
        let jar = flash(jar, "error", i18n::t("import.gone"));
        return Ok((jar, Redirect::to("/settings/import")).into_response());
    }
    let actor = Actor::User(user.id);
    let bundle = upload.bundle.clone();
    let result = core
        .with_conn(move |c| {
            let result = super::apply(c, now, actor, org_id, &bundle, &mapping);
            if let Err(e) = &result {
                super::record_failure(c, now, actor, org_id, &bundle.file_sha256, &e.to_string())?;
            }
            Ok(result)
        })
        .await?;
    match result {
        Ok((run, _)) => {
            let jar = flash(jar, "success", i18n::t("import.done"));
            Ok((jar, Redirect::to(&format!("/settings/import/run/{run}"))).into_response())
        }
        Err(ImportError::Db(e)) => Err(ApiError::internal(e)),
        Err(e) => {
            let text = error_text(&e);
            upload_error(
                &core,
                &user,
                org_id,
                &jar,
                StatusCode::UNPROCESSABLE_ENTITY,
                text,
            )
            .await
        }
    }
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "import_done.html")]
struct DonePage {
    ctx: PageCtx,
    at: String,
    done: bool,
    lines: Vec<ReportLine>,
}

async fn run_page(
    State(core): State<Core>,
    user: CurrentUser,
    scope: OrgScope,
    jar: SignedCookieJar,
    Path(run): Path<i64>,
) -> ApiResult<Response> {
    scope.require_org_admin()?;
    let org_id = scope.id();
    let tz = time_zone(&core).await?;
    let found: Option<ImportRun> = core
        .with_conn(move |c| super::get_run(c, org_id, run))
        .await?;
    let Some(found) = found else {
        return Err(ApiError::NotFound);
    };
    let (ctx, jar) = PageCtx::build(
        &core,
        Some(&user),
        &jar,
        i18n::t("import.done_title"),
        "settings",
        "import",
    )
    .await;
    let page = DonePage {
        ctx,
        at: local_time(found.at, &tz),
        done: found.done,
        lines: found.report.as_ref().map(report_lines).unwrap_or_default(),
    };
    Ok((jar, HtmlTemplate(page)).into_response())
}
