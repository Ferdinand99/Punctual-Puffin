//! The access matrix: every route of the router, for every kind of person,
//! once with an id of the person's own organisation and once with an id of
//! another organisation.
//!
//! The routes are read from the source (`.route("…", …)` calls), so a route
//! that is added without a line in [`arm`] fails
//! `every_route_of_the_router_is_classified`. Each arm says what the route
//! answers for the six roles below, with an id the role may use (`In`), with
//! an id of the other organisation (`Out`) and with an id nobody has (`Gone`).
//! An id of another organisation must be answered exactly as an id nobody
//! has: "not found" (404), or "forbidden" (403) where a role check comes
//! before the lookup. Never 200, 303 or 422, and nothing in the database may
//! change.
//!
//! Roles:
//! - `admin_home`: the instance administrator in their own organisation (1)
//! - `admin_switched`: the same person after choosing organisation 2
//! - `org_admin`: an editor with the organisation administrator flag, org 2
//! - `editor`: an editor of organisation 2
//! - `viewer`: a viewer of organisation 2
//! - `member_1`: an editor of organisation 1
//!
//! People are synthetic (alice, erin, bob, carol, dora).

mod common;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, HOST, PASSWORD, Web, add_org, add_user, put_in_org};
use jiff::Timestamp;
use punctual_puffin::clock::ManualClock;
use punctual_puffin::import::Bundle;
use punctual_puffin::org_split;
use rusqlite::Connection;
use rusqlite::types::ValueRef;

const GONE: i64 = 999_999;
const NO_UPLOAD: &str = "0123456789abcdef0123456789abcdef";

fn now() -> Timestamp {
    "2026-12-20T12:00:00Z".parse().unwrap()
}

// ---------------------------------------------------------------------------
// Which routes there are
// ---------------------------------------------------------------------------

/// Routes the kit mounts (sign-in, users, security, General). They hold no
/// organisation data; the two that are limited to the instance administrator
/// are checked here, the others are the kit's own tests' business.
const KIT: &[(&str, &str)] = &[("GET", "/settings/users"), ("GET", "/settings/general")];

/// Every route of the Puffin crate, with its method. A new route has to be
/// added here and in [`arm`].
const ROUTES: &[(&str, &str)] = &[
    ("GET", "/"),
    ("GET", "/absences"),
    ("POST", "/absences"),
    ("GET", "/absences/{id}"),
    ("POST", "/absences/{id}"),
    ("POST", "/absences/{id}/delete"),
    ("POST", "/api/hooks/ha"),
    ("POST", "/api/hooks/workout"),
    ("GET", "/calendar"),
    ("GET", "/entries"),
    ("GET", "/entries/new"),
    ("POST", "/entries/new"),
    ("GET", "/entries/{id}"),
    ("POST", "/entries/{id}"),
    ("POST", "/entries/{id}/breaks"),
    ("POST", "/entries/{id}/breaks/{bid}/delete"),
    ("POST", "/entries/{id}/delete"),
    ("GET", "/healthz"),
    ("GET", "/healthz/ticker"),
    ("GET", "/org/current"),
    ("POST", "/org/switch"),
    ("POST", "/projects/{id}/pin"),
    ("GET", "/reports"),
    ("GET", "/reports.csv"),
    ("GET", "/reports.docx"),
    ("GET", "/reports.pdf"),
    ("GET", "/review"),
    ("POST", "/review/approve"),
    ("POST", "/review/approve-week"),
    ("GET", "/review/count"),
    ("POST", "/review/revert"),
    ("GET", "/settings"),
    ("GET", "/settings/clients"),
    ("POST", "/settings/clients"),
    ("POST", "/settings/clients/{id}"),
    ("POST", "/settings/clients/{id}/archive"),
    ("GET", "/settings/import"),
    ("POST", "/settings/import"),
    ("GET", "/settings/import/{id}"),
    ("POST", "/settings/import/{id}"),
    ("POST", "/settings/import/{id}/apply"),
    ("GET", "/settings/import/run/{run}"),
    ("GET", "/settings/keys"),
    ("POST", "/settings/keys"),
    ("POST", "/settings/keys/{id}/revoke"),
    ("GET", "/settings/me"),
    ("POST", "/settings/me"),
    ("GET", "/settings/me/delete"),
    ("POST", "/settings/me/delete"),
    ("GET", "/settings/me/workouts"),
    ("GET", "/settings/org"),
    ("POST", "/settings/org"),
    ("GET", "/settings/org/people/{id}"),
    ("POST", "/settings/org/people/{id}"),
    ("GET", "/settings/org/people/{id}/delete-data"),
    ("POST", "/settings/org/people/{id}/delete-data"),
    ("GET", "/settings/org/people/{id}/split"),
    ("POST", "/settings/org/people/{id}/split"),
    ("GET", "/settings/projects"),
    ("GET", "/settings/projects/new"),
    ("POST", "/settings/projects/new"),
    ("GET", "/settings/projects/{id}"),
    ("POST", "/settings/projects/{id}"),
    ("POST", "/settings/projects/{id}/archive"),
    ("GET", "/settings/tags"),
    ("POST", "/settings/tags"),
    ("POST", "/settings/tags/{id}"),
    ("POST", "/settings/tags/{id}/delete"),
    ("GET", "/static/shell.css"),
    ("GET", "/static/shell.js"),
    ("GET", "/static/style.css"),
    ("GET", "/static/{*path}"),
    ("POST", "/timer/break"),
    ("POST", "/timer/start"),
    ("POST", "/timer/stop"),
    ("GET", "/timesheet"),
    ("GET", "/timesheet.csv"),
    ("GET", "/timesheet.docx"),
    ("GET", "/timesheet.pdf"),
    ("GET", "/workouts/quick"),
    ("POST", "/workouts/quick"),
    ("GET", "/zones"),
    ("GET", "/zones/new"),
    ("POST", "/zones/new"),
    ("GET", "/zones/{id}"),
    ("POST", "/zones/{id}"),
    ("POST", "/zones/{id}/delete"),
    ("GET", "/zones/{id}/ha"),
    ("GET", "/settings/users"),
    ("GET", "/settings/general"),
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The `(method, path)` of every `.route("…", …)` call in `src`, outside the
/// unit tests. The methods are the handler wrappers (`get`, `on_get`, `post`,
/// `.post(…)`, …) that sit directly in the call.
fn discovered() -> BTreeSet<(String, String)> {
    let mut files = Vec::new();
    rs_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut found = BTreeSet::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let text = text.split("#[cfg(test)]").next().unwrap();
        let clean: String = text
            .lines()
            .map(|l| l.find("//").map_or(l, |i| &l[..i]))
            .collect::<Vec<_>>()
            .join("\n");
        let b = clean.as_bytes();
        let mut from = 0;
        while let Some(p) = clean[from..].find(".route(") {
            let start = from + p + ".route(".len();
            from = start;
            let rest = clean[start..].trim_start();
            if !rest.starts_with('"') {
                continue;
            }
            let lit = clean.len() - rest.len() + 1;
            let end = lit + clean[lit..].find('"').unwrap();
            let path = clean[lit..end].to_string();
            let mut depth = 1;
            let mut j = end + 1;
            while j < b.len() && depth > 0 {
                match b[j] {
                    b'"' => {
                        j += 1;
                        while j < b.len() && b[j] != b'"' {
                            if b[j] == b'\\' {
                                j += 1;
                            }
                            j += 1;
                        }
                    }
                    b'(' => {
                        if depth == 1 {
                            let mut k = j;
                            while k > 0 && (b[k - 1].is_ascii_alphanumeric() || b[k - 1] == b'_') {
                                k -= 1;
                            }
                            let method = match &clean[k..j] {
                                "get" | "on_get" => Some("GET"),
                                "post" => Some("POST"),
                                "put" => Some("PUT"),
                                "patch" => Some("PATCH"),
                                "delete" => Some("DELETE"),
                                _ => None,
                            };
                            if let Some(m) = method {
                                found.insert((m.to_string(), path.clone()));
                            }
                        }
                        depth += 1;
                    }
                    b')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
        }
    }
    found
}

#[test]
fn every_route_of_the_router_is_classified() {
    let found = discovered();
    assert!(
        found.len() > 60,
        "the scan found only {} routes",
        found.len()
    );
    let known: BTreeSet<(String, String)> = ROUTES
        .iter()
        .filter(|r| !KIT.contains(r))
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    let missing: Vec<_> = found.difference(&known).collect();
    assert!(
        missing.is_empty(),
        "routes with no line in the access matrix (add them to ROUTES and to `arm`): {missing:?}"
    );
    let stale: Vec<_> = known.difference(&found).cloned().collect();
    assert!(
        stale.is_empty(),
        "lines in the access matrix for routes that no longer exist: {stale:?}"
    );
    assert_eq!(
        ROUTES.iter().collect::<BTreeSet<_>>().len(),
        ROUTES.len(),
        "a route is listed twice"
    );
}

// ---------------------------------------------------------------------------
// People, roles and objects
// ---------------------------------------------------------------------------

struct People {
    alice: i64,
    erin: i64,
    bob: i64,
    carol: i64,
    dora: i64,
}

impl People {
    /// The home organisation of a person.
    fn org_of(&self, person: i64) -> i64 {
        if person == self.alice || person == self.erin {
            1
        } else {
            2
        }
    }

    /// Somebody who is in `org`, and is not the first role there.
    fn person_of(&self, org: i64) -> i64 {
        if org == 1 { self.erin } else { self.bob }
    }
}

#[derive(Clone, Copy)]
struct Role {
    name: &'static str,
    user: &'static str,
    /// The organisation the requests work in.
    scope: i64,
    /// The person's own organisation.
    home: i64,
    /// An administrator of the organisation the requests work in.
    adm: bool,
    /// The instance administrator.
    inst: bool,
    viewer: bool,
    switched: bool,
}

const ROLES: [Role; 6] = [
    Role {
        name: "admin_home",
        user: "alice",
        scope: 1,
        home: 1,
        adm: true,
        inst: true,
        viewer: false,
        switched: false,
    },
    Role {
        name: "admin_switched",
        user: "alice",
        scope: 2,
        home: 1,
        adm: true,
        inst: true,
        viewer: false,
        switched: true,
    },
    Role {
        name: "org_admin_2",
        user: "bob",
        scope: 2,
        home: 2,
        adm: true,
        inst: false,
        viewer: false,
        switched: false,
    },
    Role {
        name: "editor_2",
        user: "carol",
        scope: 2,
        home: 2,
        adm: false,
        inst: false,
        viewer: false,
        switched: false,
    },
    Role {
        name: "viewer_2",
        user: "dora",
        scope: 2,
        home: 2,
        adm: false,
        inst: false,
        viewer: true,
        switched: false,
    },
    Role {
        name: "member_1",
        user: "erin",
        scope: 1,
        home: 1,
        adm: false,
        inst: false,
        viewer: false,
        switched: false,
    },
];

fn other(org: i64) -> i64 {
    if org == 1 { 2 } else { 1 }
}

/// Whose ids a route takes, seen from a role.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lens {
    /// The organisation the request works in (and its people).
    Scope,
    /// The person's own things: zones, keys, pins, settings. They follow the
    /// person's own organisation, not the one an administrator switched to.
    Own,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tgt {
    In,
    Out,
    Gone,
}

/// The ids a cell may name.
#[derive(Clone)]
struct Obj {
    person: i64,
    entry: i64,
    /// An entry waiting for the person's approval.
    review: i64,
    brk: i64,
    absence: i64,
    zone: i64,
    key: i64,
    project: i64,
    client: i64,
    tag: i64,
    run: i64,
    upload: String,
    /// Texts that only this organisation's rows hold (names, descriptions): no
    /// answer to a request for them from outside may contain one.
    marks: Vec<String>,
}

impl Obj {
    fn gone() -> Obj {
        Obj {
            person: GONE,
            entry: GONE,
            review: GONE,
            brk: GONE,
            absence: GONE,
            zone: GONE,
            key: GONE,
            project: GONE,
            client: GONE,
            tag: GONE,
            run: GONE,
            upload: NO_UPLOAD.to_string(),
            marks: vec![],
        }
    }
}

struct Env<'a> {
    app: &'a App,
    p: People,
    seq: Cell<i64>,
    days: Cell<i64>,
}

impl Env<'_> {
    /// A working day nobody has an absence on (June and July of 2027), a new
    /// one at every call.
    fn free_workday(&self) -> String {
        self.days.set(self.days.get() + 1);
        let k = self.days.get() - 1;
        let monday = jiff::civil::date(2027, 6, 7);
        let day = monday
            .checked_add(jiff::Span::new().days(7 * (k / 5) + k % 5))
            .unwrap();
        day.to_string()
    }

    fn next(&self) -> i64 {
        self.seq.set(self.seq.get() + 1);
        self.seq.get()
    }

    async fn last(&self, sql: &'static str) -> i64 {
        self.app.count(sql).await
    }

    /// Rows for `person` (in their own organisation) and for the organisation
    /// `org` (projects, clients, tags, an import run).
    async fn seed(&self, org: i64, person: i64) -> Obj {
        let n = self.next();
        let po = self.p.org_of(person);
        let day = 1 + n % 25;
        // A working day (no public holiday among them) with a short absence
        // on it: a hundred days, so that a day never gets full.
        let work = {
            let i = n % 100;
            let monday = match i / 20 {
                0 => jiff::civil::date(2027, 1, 4),
                1 => jiff::civil::date(2027, 2, 1),
                2 => jiff::civil::date(2027, 9, 6),
                3 => jiff::civil::date(2027, 10, 4),
                _ => jiff::civil::date(2027, 11, 1),
            };
            let w = i % 20;
            monday
                .checked_add(jiff::Span::new().days(7 * (w / 5) + w % 5))
                .unwrap()
        };
        self.app
            .exec(format!(
                "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, description)
                   VALUES ({po}, {person}, '2026-12-{day:02}T07:00:00Z', '2026-12-{day:02}T15:00:00Z',
                           'manual', 'seed {n}x')"
            ))
            .await;
        let entry = self.last("SELECT MAX(id) FROM time_entries").await;
        self.app
            .exec(format!(
                "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, description,
                                           status, review_reason)
                   VALUES ({po}, {person}, '2026-12-{day:02}T16:00:00Z', '2026-12-{day:02}T17:00:00Z',
                           'manual', 'review {n}x', 'needs_review', 'edited_by_other')"
            ))
            .await;
        let review = self.last("SELECT MAX(id) FROM time_entries").await;
        self.app
            .exec(format!(
                "INSERT INTO breaks (entry_id, minutes) VALUES ({entry}, 5);
                 INSERT INTO absences (org_id, user_id, day, kind, full_day, minutes)
                   VALUES ({po}, {person}, '{work}', 'holiday', 0, 30);"
            ))
            .await;
        let brk = self.last("SELECT MAX(id) FROM breaks").await;
        let absence = self.last("SELECT MAX(id) FROM absences").await;
        self.app
            .exec(format!(
                "INSERT INTO zones (org_id, user_id, public_id, name, created_at)
                   VALUES ({po}, {person}, 'pz_{n:016}', 'Sone {n}x', '2026-12-01T08:00:00Z');
                 INSERT INTO hook_keys (user_id, kind, label, key_hash, key_prefix)
                   VALUES ({person}, 'zone', 'seed {n}', 'seed-hash-{n}', 'pfx{n}');"
            ))
            .await;
        let zone = self.last("SELECT MAX(id) FROM zones").await;
        let key = self.last("SELECT MAX(id) FROM hook_keys").await;
        self.app
            .exec(format!(
                "INSERT INTO projects (org_id, name) VALUES ({org}, 'Praksis {n}x');
                 INSERT INTO clients (org_id, name) VALUES ({org}, 'Kunde {n}x');
                 INSERT INTO tags (org_id, name) VALUES ({org}, 'hjemme {n}x');
                 INSERT INTO imports (org_id, kind, started_at, file_sha256, status)
                   VALUES ({org}, 'solidtime', '2026-12-01T00:00:00Z', '{n}', 'done');"
            ))
            .await;
        Obj {
            person,
            entry,
            review,
            brk,
            absence,
            zone,
            key,
            project: self.last("SELECT MAX(id) FROM projects").await,
            client: self.last("SELECT MAX(id) FROM clients").await,
            tag: self.last("SELECT MAX(id) FROM tags").await,
            run: self.last("SELECT MAX(id) FROM imports").await,
            upload: NO_UPLOAD.to_string(),
            marks: vec![
                format!("Praksis {n}x"),
                format!("Kunde {n}x"),
                format!("hjemme {n}x"),
                format!("Sone {n}x"),
                format!("seed {n}x"),
                format!("review {n}x"),
            ],
        }
    }

    /// A waiting upload of `user` in `org` (a person has one at a time).
    fn upload(&self, user: i64, org: i64) -> String {
        let bundle = Bundle {
            organizations: vec![],
            members: vec![],
            clients: vec![],
            projects: vec![],
            tasks: vec![],
            tags: vec![],
            entries: vec![],
            version: "1.0".into(),
            file_sha256: "f".repeat(64),
        };
        self.app
            .puffin
            .imports
            .put(user, org, now(), "export.zip", bundle)
            .expect("the upload is kept")
    }

    /// No timer runs for `user`, so that a start is a start.
    async fn stop_timers(&self, user: i64) {
        self.app
            .exec(format!(
                "DELETE FROM time_entries WHERE user_id = {user} AND end_at IS NULL"
            ))
            .await;
    }

    fn id_of(&self, name: &str) -> i64 {
        match name {
            "alice" => self.p.alice,
            "erin" => self.p.erin,
            "bob" => self.p.bob,
            "carol" => self.p.carol,
            _ => self.p.dora,
        }
    }
}

// ---------------------------------------------------------------------------
// The cells
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum M {
    Get,
    Post,
    /// The solidtime upload, with a file that is no export.
    Upload,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Takes an id: run with an id of the role's own organisation, of the
    /// other one and with one nobody has.
    Id,
    /// Takes no id: run once.
    Free,
    /// Takes no id in the path, but a form field or a query value names an id
    /// of the other organisation: run once, and it must be refused.
    FormRef,
}

struct Spec {
    label: &'static str,
    method: M,
    path: String,
    form: Vec<(&'static str, String)>,
    e_in: u16,
    e_out: u16,
    e_gone: Option<u16>,
    kind: Kind,
    /// Texts the answer must hold (for answers that are a page).
    contains: Vec<String>,
}

fn id_cell(
    label: &'static str,
    method: M,
    path: String,
    form: Vec<(&'static str, String)>,
    e_in: u16,
    e_out: u16,
) -> Spec {
    Spec {
        label,
        method,
        path,
        form,
        e_in,
        e_out,
        e_gone: None,
        kind: Kind::Id,
        contains: vec![],
    }
}

fn free(
    label: &'static str,
    method: M,
    path: String,
    form: Vec<(&'static str, String)>,
    exp: u16,
) -> Spec {
    Spec {
        label,
        method,
        path,
        form,
        e_in: exp,
        e_out: exp,
        e_gone: None,
        kind: Kind::Free,
        contains: vec![],
    }
}

fn form_ref(
    label: &'static str,
    method: M,
    path: String,
    form: Vec<(&'static str, String)>,
    exp: u16,
) -> Spec {
    Spec {
        kind: Kind::FormRef,
        ..free(label, method, path, form, exp)
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

/// The form the entry page sends: a day and times (the page fills them in),
/// plus what the cell changes. A form without them is a mistake (422).
fn entry_form(extra: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("date", s("2026-12-15")),
        ("start", s("09:00")),
        ("end", s("10:00")),
    ];
    if !extra.iter().any(|(k, _)| *k == "description") {
        f.push(("description", s("fra matrisen")));
    }
    f.extend(extra);
    f
}

/// The lens of a route: whose ids it takes.
fn lens(path: &str) -> Lens {
    if path.starts_with("/zones")
        || path.starts_with("/settings/keys")
        || path.starts_with("/projects/")
        || path.starts_with("/settings/me")
        || path.starts_with("/workouts")
    {
        Lens::Own
    } else {
        Lens::Scope
    }
}

/// A time page that takes `?user=`: the person's own, then somebody else's
/// of the other organisation. Without `?user=` the page is the role's own (or,
/// for the switched administrator, the first person of the other
/// organisation).
fn time_page(path: &str, o: &Obj) -> Vec<Spec> {
    vec![
        id_cell(
            "?user=",
            M::Get,
            format!("{path}?user={}", o.person),
            vec![],
            200,
            404,
        ),
        free("no ?user=", M::Get, path.to_string(), vec![], 200),
    ]
}

/// What a route answers. `o` holds the ids of the cell, `x` ids of the other
/// organisation (for forms that name them).
#[allow(clippy::too_many_lines)]
fn arm(r: &Role, route: (&str, &str), o: &Obj, x: &Obj, e: &Env<'_>) -> Vec<Spec> {
    let (v, adm, inst, sw) = (r.viewer, r.adm, r.inst, r.switched);
    // A change by a viewer is refused (403) once the person is found; one
    // that has no person to find is refused first.
    let write_in: u16 = if v { 403 } else { 303 };
    let write_form_err: u16 = if v { 403 } else { 422 };
    // A route that checks the role before it looks anything up.
    let gate: u16 = if v { 403 } else { 404 };
    let person_q = |p: i64| format!("?user={p}");
    let m = |path: &str| path.to_string();
    let nm = e.next();
    match route {
        // ---- the time pages ----
        ("GET", p @ ("/" | "/entries" | "/calendar" | "/absences" | "/review" | "/timesheet")) => {
            time_page(p, o)
        }
        ("GET", p @ ("/timesheet.csv" | "/timesheet.pdf" | "/timesheet.docx")) => time_page(p, o),
        ("GET", p @ ("/reports" | "/reports.csv" | "/reports.pdf" | "/reports.docx")) => {
            let mut v = time_page(p, o);
            // `user=all` is everyone of the organisation, for those who see
            // others, and nothing for the rest.
            v.push(free(
                "?user=all",
                M::Get,
                format!("{p}?user=all"),
                vec![],
                if adm { 200 } else { 404 },
            ));
            // A filter names an id of the organisation the report is about.
            // An id that organisation does not have (another one's, or
            // nobody's) is not a name: the report is empty and the filter
            // line says `#id`. Nothing of the other organisation is in it.
            for (label, key, id) in [
                ("project filter", "project", x.project),
                ("client filter", "client", x.client),
                ("tag filter", "tag", x.tag),
            ] {
                let mut c = form_ref(
                    label,
                    M::Get,
                    format!("{p}?user={}&{key}={id}", o.person),
                    vec![],
                    200,
                );
                if p == "/reports" {
                    c.contains = vec![format!("#{id}")];
                }
                v.push(c);
            }
            v
        }
        ("GET", "/review/count") => vec![free("count", M::Get, m("/review/count"), vec![], 200)],
        // ---- entries ----
        ("GET", "/entries/new") => vec![id_cell(
            "?user=",
            M::Get,
            format!("/entries/new{}", person_q(o.person)),
            vec![],
            if v { 403 } else { 200 },
            404,
        )],
        ("POST", "/entries/new") => {
            let base = |person: i64, extra: Vec<(&'static str, String)>| {
                let mut f = vec![
                    ("user", person.to_string()),
                    ("date", s("2026-12-15")),
                    ("start", s("09:00")),
                    ("end", s("10:00")),
                    ("description", s("fra matrisen")),
                ];
                f.extend(extra);
                f
            };
            vec![
                id_cell(
                    "person",
                    M::Post,
                    m("/entries/new"),
                    base(o.person, vec![]),
                    write_in,
                    404,
                ),
                form_ref(
                    "foreign project",
                    M::Post,
                    m("/entries/new"),
                    base(
                        e.id_of(if sw { "bob" } else { r.user }),
                        vec![("project_id", x.project.to_string())],
                    ),
                    write_form_err,
                ),
                form_ref(
                    "foreign tag",
                    M::Post,
                    m("/entries/new"),
                    base(
                        e.id_of(if sw { "bob" } else { r.user }),
                        vec![("tags", s("1")), ("tag_id", x.tag.to_string())],
                    ),
                    write_form_err,
                ),
            ]
        }
        ("GET", "/entries/{id}") => vec![id_cell(
            "entry",
            M::Get,
            format!("/entries/{}", o.entry),
            vec![],
            200,
            404,
        )],
        ("POST", "/entries/{id}") => vec![
            id_cell(
                "entry",
                M::Post,
                format!("/entries/{}", o.entry),
                entry_form(vec![("description", format!("ny {nm}"))]),
                write_in,
                404,
            ),
            form_ref(
                "foreign project",
                M::Post,
                format!("/entries/{}", o.entry),
                entry_form(vec![("project_id", x.project.to_string())]),
                write_form_err,
            ),
        ],
        ("POST", "/entries/{id}/delete") => vec![id_cell(
            "entry",
            M::Post,
            format!("/entries/{}/delete", o.entry),
            vec![],
            // Only the person deletes their own time.
            if v || sw { 403 } else { 303 },
            404,
        )],
        ("POST", "/entries/{id}/breaks") => vec![id_cell(
            "entry",
            M::Post,
            format!("/entries/{}/breaks", o.entry),
            vec![("minutes", s("5"))],
            write_in,
            404,
        )],
        ("POST", "/entries/{id}/breaks/{bid}/delete") => vec![
            id_cell(
                "break",
                M::Post,
                format!("/entries/{}/breaks/{}/delete", o.entry, o.brk),
                vec![],
                write_in,
                404,
            ),
            form_ref(
                "break of another organisation's entry",
                M::Post,
                format!("/entries/{}/breaks/{}/delete", o.entry, x.brk),
                vec![],
                if v { 403 } else { 404 },
            ),
        ],
        // ---- the timer (always the person's own) ----
        ("POST", "/timer/start") => vec![
            free("start", M::Post, m("/timer/start"), vec![], write_in),
            form_ref(
                "foreign project",
                M::Post,
                m("/timer/start"),
                vec![("project_id", x.project.to_string())],
                // A message on Today, not a started timer.
                write_in,
            ),
        ],
        ("POST", "/timer/stop") => vec![
            id_cell(
                "user=",
                M::Post,
                m("/timer/stop"),
                vec![("user", o.person.to_string())],
                write_in,
                404,
            ),
            free("own", M::Post, m("/timer/stop"), vec![], write_in),
        ],
        ("POST", "/timer/break") => vec![free(
            "pause",
            M::Post,
            m("/timer/break"),
            vec![("action", s("start"))],
            write_in,
        )],
        // ---- absences ----
        ("POST", "/absences") => vec![id_cell(
            "person",
            M::Post,
            m("/absences"),
            vec![
                ("user", o.person.to_string()),
                ("day", e.free_workday()),
                ("kind", s("holiday")),
                ("full_day", s("1")),
            ],
            write_in,
            404,
        )],
        ("GET", "/absences/{id}") => vec![id_cell(
            "absence",
            M::Get,
            format!("/absences/{}", o.absence),
            vec![],
            200,
            404,
        )],
        ("POST", "/absences/{id}") => vec![id_cell(
            "absence",
            M::Post,
            format!("/absences/{}", o.absence),
            vec![("note", format!("ny {nm}"))],
            write_in,
            404,
        )],
        ("POST", "/absences/{id}/delete") => vec![id_cell(
            "absence",
            M::Post,
            format!("/absences/{}/delete", o.absence),
            vec![],
            if v || sw { 403 } else { 303 },
            404,
        )],
        // ---- review ----
        ("POST", "/review/approve") | ("POST", "/review/revert") => vec![id_cell(
            "entry",
            M::Post,
            m(route.1),
            vec![("kind", s("entry")), ("id", o.review.to_string())],
            // Seeing the entry is enough to be asked; only the person decides.
            if sw { 403 } else { 303 },
            404,
        )],
        ("POST", "/review/approve-week") => vec![free(
            "week",
            M::Post,
            m("/review/approve-week"),
            vec![("week", s("2026-W51"))],
            if sw { 404 } else { 303 },
        )],
        // ---- the organisation switch ----
        ("GET", "/org/current") => vec![free("current", M::Get, m("/org/current"), vec![], 200)],
        ("POST", "/org/switch") => vec![
            // Choosing an organisation that exists. The runner puts the
            // choice back afterwards.
            free(
                "own scope",
                M::Post,
                m("/org/switch"),
                vec![("org", r.scope.to_string())],
                if inst { 303 } else { 403 },
            ),
            free(
                "the other organisation",
                M::Post,
                m("/org/switch"),
                vec![("org", other(r.scope).to_string())],
                if inst { 303 } else { 403 },
            ),
            free(
                "no such organisation",
                M::Post,
                m("/org/switch"),
                vec![("org", GONE.to_string())],
                if inst { 404 } else { 403 },
            ),
        ],
        // ---- zones, keys and settings are the person's own ----
        ("GET", "/zones") => vec![free("list", M::Get, m("/zones"), vec![], 200)],
        ("GET", "/zones/new") => vec![free(
            "form",
            M::Get,
            m("/zones/new"),
            vec![],
            if v { 403 } else { 200 },
        )],
        ("POST", "/zones/new") => vec![
            free(
                "new",
                M::Post,
                m("/zones/new"),
                vec![("name", format!("Sone {nm}"))],
                write_in,
            ),
            form_ref(
                "foreign project",
                M::Post,
                m("/zones/new"),
                vec![
                    ("name", format!("Sone {nm}")),
                    ("project_id", x.project.to_string()),
                ],
                write_form_err,
            ),
            form_ref(
                "foreign tag",
                M::Post,
                m("/zones/new"),
                vec![
                    ("name", format!("Sone {nm}")),
                    ("tags", s("1")),
                    ("tag_id", x.tag.to_string()),
                ],
                write_form_err,
            ),
        ],
        ("GET", "/zones/{id}") => vec![id_cell(
            "zone",
            M::Get,
            format!("/zones/{}", o.zone),
            vec![],
            200,
            404,
        )],
        ("POST", "/zones/{id}") => vec![
            id_cell(
                "zone",
                M::Post,
                format!("/zones/{}", o.zone),
                vec![("name", format!("Sone {nm}"))],
                write_in,
                gate,
            ),
            form_ref(
                "foreign project",
                M::Post,
                format!("/zones/{}", o.zone),
                vec![
                    ("name", format!("Sone {nm}")),
                    ("project_id", x.project.to_string()),
                ],
                write_form_err,
            ),
        ],
        ("POST", "/zones/{id}/delete") => vec![id_cell(
            "zone",
            M::Post,
            format!("/zones/{}/delete", o.zone),
            vec![],
            write_in,
            gate,
        )],
        ("GET", "/zones/{id}/ha") => vec![id_cell(
            "zone",
            M::Get,
            format!("/zones/{}/ha", o.zone),
            vec![],
            200,
            404,
        )],
        ("GET", "/settings/keys") => vec![free("list", M::Get, m("/settings/keys"), vec![], 200)],
        ("POST", "/settings/keys") => vec![free(
            "new",
            M::Post,
            m("/settings/keys"),
            vec![("label", format!("nøkkel {nm}")), ("kind", s("zone"))],
            write_in,
        )],
        ("POST", "/settings/keys/{id}/revoke") => vec![id_cell(
            "key",
            M::Post,
            format!("/settings/keys/{}/revoke", o.key),
            vec![],
            // Revoking takes access away, so a viewer may.
            303,
            404,
        )],
        ("GET", "/settings") => vec![free("home", M::Get, m("/settings"), vec![], 303)],
        ("GET", "/settings/me") => vec![free("page", M::Get, m("/settings/me"), vec![], 200)],
        ("POST", "/settings/me") => vec![
            free(
                "save",
                M::Post,
                m("/settings/me"),
                vec![("vacation_days", s("25"))],
                write_in,
            ),
            form_ref(
                "foreign workout project",
                M::Post,
                m("/settings/me"),
                vec![("workout_project_id", x.project.to_string())],
                write_form_err,
            ),
        ],
        ("GET", "/settings/me/delete") => {
            vec![free("page", M::Get, m("/settings/me/delete"), vec![], 200)]
        }
        ("POST", "/settings/me/delete") => vec![free(
            "wrong confirmation",
            M::Post,
            m("/settings/me/delete"),
            vec![("confirm", s("ingen")), ("password", s("feil"))],
            422,
        )],
        ("GET", "/settings/me/workouts") => {
            vec![free(
                "page",
                M::Get,
                m("/settings/me/workouts"),
                vec![],
                200,
            )]
        }
        ("GET", "/workouts/quick") => vec![free(
            "form",
            M::Get,
            m("/workouts/quick"),
            vec![],
            if v { 403 } else { 200 },
        )],
        ("POST", "/workouts/quick") => {
            let quick = |project: i64| {
                vec![
                    ("type", s("running")),
                    ("date", s("2026-12-10")),
                    ("start", s("07:00")),
                    ("minutes", s("30")),
                    ("project_id", project.to_string()),
                ]
            };
            vec![
                free(
                    "own project",
                    M::Post,
                    m("/workouts/quick"),
                    quick(o.project),
                    write_in,
                ),
                form_ref(
                    "foreign project",
                    M::Post,
                    m("/workouts/quick"),
                    quick(x.project),
                    write_form_err,
                ),
            ]
        }
        // ---- projects, clients, tags (the organisation of the request) ----
        ("GET", "/settings/projects") => {
            vec![free("list", M::Get, m("/settings/projects"), vec![], 200)]
        }
        ("GET", "/settings/projects/new") => vec![free(
            "form",
            M::Get,
            m("/settings/projects/new"),
            vec![],
            if v { 403 } else { 200 },
        )],
        ("POST", "/settings/projects/new") => vec![
            free(
                "new",
                M::Post,
                m("/settings/projects/new"),
                vec![("name", format!("Praksis {nm}")), ("color", s("slate"))],
                write_in,
            ),
            form_ref(
                "foreign client",
                M::Post,
                m("/settings/projects/new"),
                vec![
                    ("name", format!("Praksis {nm}")),
                    ("color", s("slate")),
                    ("client_id", x.client.to_string()),
                ],
                write_form_err,
            ),
        ],
        ("GET", "/settings/projects/{id}") => vec![id_cell(
            "project",
            M::Get,
            format!("/settings/projects/{}", o.project),
            vec![],
            if v { 403 } else { 200 },
            gate,
        )],
        ("POST", "/settings/projects/{id}") => vec![
            id_cell(
                "project",
                M::Post,
                format!("/settings/projects/{}", o.project),
                vec![("name", format!("Praksis {nm}")), ("color", s("slate"))],
                write_in,
                gate,
            ),
            form_ref(
                "foreign client",
                M::Post,
                format!("/settings/projects/{}", o.project),
                vec![
                    ("name", format!("Praksis {nm}")),
                    ("color", s("slate")),
                    ("client_id", x.client.to_string()),
                ],
                write_form_err,
            ),
        ],
        ("POST", "/settings/projects/{id}/archive") => vec![id_cell(
            "project",
            M::Post,
            format!("/settings/projects/{}/archive", o.project),
            vec![],
            write_in,
            gate,
        )],
        ("POST", "/projects/{id}/pin") => vec![id_cell(
            "project",
            M::Post,
            format!("/projects/{}/pin", o.project),
            vec![("pinned", s("1"))],
            write_in,
            gate,
        )],
        ("GET", "/settings/clients") => {
            vec![free("list", M::Get, m("/settings/clients"), vec![], 200)]
        }
        ("POST", "/settings/clients") => vec![free(
            "new",
            M::Post,
            m("/settings/clients"),
            vec![("name", format!("Kunde {nm}"))],
            write_in,
        )],
        ("POST", "/settings/clients/{id}") => vec![id_cell(
            "client",
            M::Post,
            format!("/settings/clients/{}", o.client),
            vec![("name", format!("Kunde {nm}"))],
            write_in,
            gate,
        )],
        ("POST", "/settings/clients/{id}/archive") => vec![id_cell(
            "client",
            M::Post,
            format!("/settings/clients/{}/archive", o.client),
            vec![],
            write_in,
            gate,
        )],
        ("GET", "/settings/tags") => vec![free("list", M::Get, m("/settings/tags"), vec![], 200)],
        ("POST", "/settings/tags") => vec![free(
            "new",
            M::Post,
            m("/settings/tags"),
            vec![("name", format!("hjemme {nm}"))],
            write_in,
        )],
        ("POST", "/settings/tags/{id}") => vec![id_cell(
            "tag",
            M::Post,
            format!("/settings/tags/{}", o.tag),
            vec![("name", format!("hjemme {nm}"))],
            write_in,
            gate,
        )],
        ("POST", "/settings/tags/{id}/delete") => vec![id_cell(
            "tag",
            M::Post,
            format!("/settings/tags/{}/delete", o.tag),
            vec![],
            write_in,
            gate,
        )],
        // ---- the organisation's own pages ----
        ("GET", "/settings/org") => vec![free(
            "page",
            M::Get,
            m("/settings/org"),
            vec![],
            if adm { 200 } else { 403 },
        )],
        ("POST", "/settings/org") => vec![free(
            "save",
            M::Post,
            m("/settings/org"),
            vec![
                ("name", format!("Org {nm}")),
                ("admin_sees_all", s("1")),
                ("max_timer_hours", s("12")),
                ("holiday_calendar", s("no")),
            ],
            if adm { 303 } else { 403 },
        )],
        ("GET", "/settings/org/people/{id}") => vec![id_cell(
            "person",
            M::Get,
            format!("/settings/org/people/{}", o.person),
            vec![],
            if adm { 200 } else { 403 },
            if adm { 404 } else { 403 },
        )],
        ("POST", "/settings/org/people/{id}") => vec![id_cell(
            "person",
            M::Post,
            format!("/settings/org/people/{}", o.person),
            vec![("target", s("37,5"))],
            if adm { 303 } else { 403 },
            if adm { 404 } else { 403 },
        )],
        ("GET", "/settings/org/people/{id}/delete-data") => vec![id_cell(
            "person",
            M::Get,
            format!("/settings/org/people/{}/delete-data", o.person),
            vec![],
            if inst { 200 } else { 403 },
            if inst { 404 } else { 403 },
        )],
        ("POST", "/settings/org/people/{id}/delete-data") => vec![id_cell(
            "person",
            M::Post,
            format!("/settings/org/people/{}/delete-data", o.person),
            vec![("confirm", s("ingen")), ("password", s("feil"))],
            if inst { 422 } else { 403 },
            if inst { 404 } else { 403 },
        )],
        ("GET", "/settings/org/people/{id}/split") => vec![id_cell(
            "person",
            M::Get,
            format!("/settings/org/people/{}/split", o.person),
            vec![],
            if inst { 200 } else { 403 },
            if inst { 404 } else { 403 },
        )],
        ("POST", "/settings/org/people/{id}/split") => vec![id_cell(
            "person",
            M::Post,
            format!("/settings/org/people/{}/split", o.person),
            vec![("name", s("Ny")), ("password", s("feil"))],
            if inst { 422 } else { 403 },
            if inst { 404 } else { 403 },
        )],
        // ---- import ----
        ("GET", "/settings/import") => vec![free(
            "page",
            M::Get,
            m("/settings/import"),
            vec![],
            if adm { 200 } else { 403 },
        )],
        ("POST", "/settings/import") => vec![free(
            "upload",
            M::Upload,
            m("/settings/import"),
            vec![],
            if adm { 422 } else { 403 },
        )],
        ("GET", "/settings/import/{id}") => {
            let mut c = id_cell(
                "upload",
                M::Get,
                format!("/settings/import/{}", o.upload),
                vec![],
                if adm { 200 } else { 403 },
                if adm { 404 } else { 403 },
            );
            // An upload nobody has is "gone", a message on the upload page.
            c.e_gone = Some(if adm { 303 } else { 403 });
            vec![c]
        }
        ("POST", "/settings/import/{id}") => {
            let mut c = id_cell(
                "upload",
                M::Post,
                format!("/settings/import/{}", o.upload),
                vec![],
                if adm { 200 } else { 403 },
                if adm { 404 } else { 403 },
            );
            c.e_gone = Some(if adm { 303 } else { 403 });
            vec![c]
        }
        ("POST", "/settings/import/{id}/apply") => {
            let mut c = id_cell(
                "upload",
                M::Post,
                format!("/settings/import/{}/apply", o.upload),
                vec![],
                if adm { 200 } else { 403 },
                if adm { 404 } else { 403 },
            );
            c.e_gone = Some(if adm { 303 } else { 403 });
            vec![c]
        }
        ("GET", "/settings/import/run/{run}") => vec![id_cell(
            "run",
            M::Get,
            format!("/settings/import/run/{}", o.run),
            vec![],
            if adm { 200 } else { 403 },
            if adm { 404 } else { 403 },
        )],
        // ---- programs and public files ----
        ("POST", "/api/hooks/ha" | "/api/hooks/workout") => {
            vec![free("no key", M::Post, m(route.1), vec![], 401)]
        }
        (
            "GET",
            "/healthz" | "/healthz/ticker" | "/static/shell.css" | "/static/shell.js"
            | "/static/style.css",
        ) => {
            vec![free("public", M::Get, m(route.1), vec![], 200)]
        }
        ("GET", "/static/{*path}") => vec![free(
            "no such file",
            M::Get,
            m("/static/no-such-file.txt"),
            vec![],
            404,
        )],
        // ---- the kit's ---
        ("GET", "/settings/users" | "/settings/general") => vec![free(
            "instance administrator only",
            M::Get,
            m(route.1),
            vec![],
            if inst { 200 } else { 403 },
        )],
        other => panic!("no arm for {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Running them
// ---------------------------------------------------------------------------

const BOUNDARY: &str = "puffin-matrix-boundary-7d3f";

fn upload_request() -> Request<Body> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.zip\"\r\nContent-Type: application/zip\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(b"PK\x03\x04notreally");
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Request::post("/settings/import")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header(header::ORIGIN, format!("http://{HOST}"))
        .body(Body::from(body))
        .unwrap()
}

fn text(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => format!("'{}'", String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => format!("x{}", b.len()),
    }
}

/// Every row of Puffin's tables, as text.
async fn fingerprint(app: &App) -> Vec<String> {
    app.puffin
        .core
        .with_conn(|c: &mut Connection| {
            let mut out = Vec::new();
            for (table, _) in org_split::TABLES {
                let mut stmt = c.prepare(&format!("SELECT * FROM \"{table}\""))?;
                let n = stmt.column_count();
                let mut rows: Vec<String> = stmt
                    .query_map([], |r| {
                        Ok((0..n)
                            .map(|i| text(r.get_ref(i).unwrap()))
                            .collect::<Vec<_>>()
                            .join("|"))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                rows.sort();
                out.push(format!("{table}: {}", rows.join(" ; ")));
            }
            Ok(out)
        })
        .await
        .unwrap()
}

fn changed(before: &[String], after: &[String]) -> Vec<String> {
    before
        .iter()
        .zip(after)
        .filter(|(b, a)| b != a)
        .map(|(b, _)| b.split(':').next().unwrap_or("").to_string())
        .collect()
}

struct World<'a> {
    env: Env<'a>,
    webs: Vec<Web<'a>>,
}

async fn world(app: &App) -> World<'_> {
    let alice = add_user(app, "alice", "admin").await;
    let erin = add_user(app, "erin", "editor").await;
    let bob = add_user(app, "bob", "editor").await;
    let carol = add_user(app, "carol", "editor").await;
    let dora = add_user(app, "dora", "viewer").await;
    assert_eq!(add_org(app, "Andre").await, 2);
    put_in_org(app, alice, 1, false).await;
    put_in_org(app, erin, 1, false).await;
    put_in_org(app, bob, 2, true).await;
    put_in_org(app, carol, 2, false).await;
    put_in_org(app, dora, 2, false).await;
    // A weekly target, so that a full day can be an absence.
    for id in [alice, erin, bob, carol, dora] {
        app.exec(format!(
            "INSERT INTO member_targets (user_id, valid_from, weekly_target_min)\n                VALUES ({id}, '2026-01-05', 2250)"
        ))
        .await;
    }
    let mut webs = Vec::new();
    for role in &ROLES {
        let mut web = Web::anonymous(app);
        let res = web
            .post("/login", &[("username", role.user), ("password", PASSWORD)])
            .await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
        if role.switched {
            let res = web.post("/org/switch", &[("org", "2")]).await;
            assert_eq!(res.status, StatusCode::SEE_OTHER);
        }
        webs.push(web);
    }
    World {
        env: Env {
            app,
            p: People {
                alice,
                erin,
                bob,
                carol,
                dora,
            },
            seq: Cell::new(0),
            days: Cell::new(0),
        },
        webs,
    }
}

/// Who and what a cell is about, for the failure message.
fn describe(r: &Role, route: (&str, &str), t: &str, label: &str, c: &Spec) -> String {
    format!(
        "{} {} [{}] as {} ({t}): {} {:?}",
        route.0, route.1, label, r.name, c.path, c.form
    )
}

/// Runs the whole matrix and returns what went wrong.
async fn run_matrix(w: &mut World<'_>) -> (usize, Vec<String>) {
    let mut bad = Vec::new();
    let mut cells = 0;
    for (ri, r) in ROLES.iter().enumerate() {
        let me = w.env.id_of(r.user);
        for route in ROUTES {
            // The org switch changes the browser; it is run separately below.
            if route.1 == "/org/switch" {
                continue;
            }
            let lens = lens(route.1);
            let (in_org, out_org, in_person) = match lens {
                Lens::Scope => (
                    r.scope,
                    other(r.scope),
                    if r.switched { w.env.p.bob } else { me },
                ),
                Lens::Own => (r.home, other(r.home), me),
            };
            let out_person = w.env.p.person_of(out_org);
            for tgt in [Tgt::In, Tgt::Out, Tgt::Gone] {
                let o = match tgt {
                    Tgt::In => w.env.seed(in_org, in_person).await,
                    Tgt::Out => w.env.seed(out_org, out_person).await,
                    Tgt::Gone => Obj::gone(),
                };
                // Ids of the other organisation, for the forms that name them
                // (only the cells that run once, on `In`, use them).
                let x = if tgt == Tgt::In {
                    w.env.seed(out_org, out_person).await
                } else {
                    Obj::gone()
                };
                let mut o = o;
                if route.1.starts_with("/settings/import/{id}") {
                    o.upload = match tgt {
                        Tgt::In => w.env.upload(me, in_org),
                        Tgt::Out => w.env.upload(me, out_org),
                        Tgt::Gone => NO_UPLOAD.to_string(),
                    };
                }
                let specs = arm(r, *route, &o, &x, &w.env);
                for c in specs {
                    let wanted = match (c.kind, tgt) {
                        (Kind::Id, Tgt::In) => c.e_in,
                        (Kind::Id, Tgt::Out) => c.e_out,
                        (Kind::Id, Tgt::Gone) => c.e_gone.unwrap_or(c.e_out),
                        (_, Tgt::In) => c.e_in,
                        _ => continue,
                    };
                    cells += 1;
                    if route.1 == "/timer/start" || route.1 == "/timer/stop" {
                        w.env.stop_timers(me).await;
                    }
                    let refused = matches!(wanted, 403 | 404 | 422 | 401);
                    let before = if refused {
                        Some(fingerprint(w.env.app).await)
                    } else {
                        None
                    };
                    let web = &mut w.webs[ri];
                    let res = match c.method {
                        M::Get => web.get(&c.path).await,
                        M::Post => {
                            let form: Vec<(&str, &str)> =
                                c.form.iter().map(|(k, v)| (*k, v.as_str())).collect();
                            web.post(&c.path, &form).await
                        }
                        M::Upload => web.send(upload_request()).await,
                    };
                    let t = format!("{tgt:?}");
                    if res.status.as_u16() != wanted {
                        bad.push(format!(
                            "{}: wanted {wanted}, got {}{}",
                            describe(r, *route, &t, c.label, &c),
                            res.status.as_u16(),
                            callout_of(&res.body)
                        ));
                    }
                    // What the other organisation holds never reaches the
                    // answer: not its names, not its descriptions.
                    let foreign: &[String] = match (c.kind, tgt) {
                        (Kind::Id, Tgt::Out) => &o.marks,
                        (Kind::FormRef, _) => &x.marks,
                        _ => &[],
                    };
                    for mark in foreign {
                        if res.body.contains(mark.as_str()) {
                            bad.push(format!(
                                "{}: the answer holds {mark:?} of the other organisation",
                                describe(r, *route, &t, c.label, &c)
                            ));
                        }
                    }
                    for need in &c.contains {
                        if !res.body.contains(need.as_str()) {
                            bad.push(format!(
                                "{}: the answer lacks {need:?}",
                                describe(r, *route, &t, c.label, &c)
                            ));
                        }
                    }
                    if let Some(before) = before {
                        let after = fingerprint(w.env.app).await;
                        let diff = changed(&before, &after);
                        if !diff.is_empty() {
                            bad.push(format!(
                                "{}: answered {} but changed {diff:?}",
                                describe(r, *route, &t, c.label, &c),
                                res.status.as_u16()
                            ));
                        }
                    }
                }
                // At most a few uploads wait at a time: take this one away.
                w.env.app.puffin.imports.forget_user(me);
            }
        }
    }
    // The organisation switch, with the choice put back after each cell.
    for (ri, r) in ROLES.iter().enumerate() {
        let x = Obj::gone();
        for c in arm(r, ("POST", "/org/switch"), &x, &x, &w.env) {
            cells += 1;
            let form: Vec<(&str, &str)> = c.form.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let web = &mut w.webs[ri];
            let res = web.post(&c.path, &form).await;
            if res.status.as_u16() != c.e_in {
                bad.push(format!(
                    "{}: wanted {}, got {}",
                    describe(r, ("POST", "/org/switch"), "Free", c.label, &c),
                    c.e_in,
                    res.status.as_u16()
                ));
            }
            if r.inst {
                let back = r.scope.to_string();
                let res = web.post("/org/switch", &[("org", &back)]).await;
                assert_eq!(res.status, StatusCode::SEE_OTHER);
            }
        }
    }
    (cells, bad)
}

#[tokio::test]
async fn every_route_answers_every_role_as_the_matrix_says() {
    let app = App::with_clock(Arc::new(ManualClock::new(now()))).await;
    let mut w = world(&app).await;
    let (cells, bad) = run_matrix(&mut w).await;
    println!("access matrix: {cells} cells, {} wrong", bad.len());
    assert!(
        bad.is_empty(),
        "{} of {cells} cells are wrong:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(cells > 1300, "only {cells} cells ran");
    // No cell, not even one that answered 200 or 303, left a reference from
    // one organisation to another.
    let crossing = app
        .puffin
        .core
        .with_conn(|c: &mut Connection| org_split::mismatches(c))
        .await
        .unwrap();
    assert!(
        crossing.is_empty(),
        "the matrix left references across organisations: {crossing:?}"
    );
}

/// The message a page shows above its form, for the failure report.
fn callout_of(body: &str) -> String {
    let Some(i) = body.find("status-danger") else {
        return String::new();
    };
    let mut out = String::new();
    let mut in_tag = false;
    for ch in body[i..].chars().take(400) {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag && !c.is_whitespace() || (!in_tag && c == ' ') => out.push(c),
            _ => {}
        }
    }
    format!(" [{}]", out.trim())
}
