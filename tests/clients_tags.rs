//! Clients and tags: the model (names unique without regard to case, audit,
//! organisation scoping), the settings pages, tags on entries and zones, and
//! the filters of the week list.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, Res, Web, add_user};
use jiff::Timestamp;
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clients::{self, Client};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::names::NameError;
use punctual_puffin::org::DEFAULT_ORG_ID as ORG_ID;
use punctual_puffin::projects::{self, ProjectInput};
use punctual_puffin::tags;
use punctual_puffin::zones::ticker;
use punctual_puffin::zones::{self, ZoneInput};
use rusqlite::Connection;
use serde_json::json;

fn at(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Friday 11 December 2026, 10:00 in Oslo (week 50).
fn now() -> Timestamp {
    at("2026-12-11T09:00:00Z")
}

async fn app() -> (App, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(now()));
    (App::with_clock(clock.clone()).await, clock)
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

async fn make_client(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        Ok(clients::insert(c, now(), Actor::System, ORG_ID, name).unwrap())
    })
    .await
}

async fn make_tag(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        Ok(tags::insert(c, now(), Actor::System, ORG_ID, name).unwrap())
    })
    .await
}

async fn make_project(app: &App, name: &'static str, client: Option<i64>) -> i64 {
    db(app, move |c| {
        Ok(projects::insert(
            c,
            now(),
            Actor::System,
            ORG_ID,
            &ProjectInput {
                name: name.into(),
                color: "teal".into(),
                client_id: client,
                counts_toward_target: true,
            },
        )
        .unwrap())
    })
    .await
}

async fn client_names(app: &App, archived: bool) -> Vec<String> {
    db(app, move |c| {
        Ok(clients::list(c, ORG_ID, archived)?
            .into_iter()
            .map(|c| c.name)
            .collect())
    })
    .await
}

async fn tag_names(app: &App) -> Vec<String> {
    db(app, |c| {
        Ok(tags::list(c, ORG_ID)?.into_iter().map(|t| t.name).collect())
    })
    .await
}

fn is_see_other(res: &Res) -> bool {
    res.status == StatusCode::SEE_OTHER
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

#[tokio::test]
async fn client_name_unique_case_insensitive() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice.post("/settings/clients", &[("name", "Kunde")]).await;
    assert!(is_see_other(&res), "{}", res.body);
    let res = alice.post("/settings/clients", &[("name", "kunde")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        res.body.contains("Det finnes allerede") || res.body.contains("There is already"),
        "{}",
        res.body
    );
    // What was typed stays in the field.
    assert!(res.body.contains(r#"value="kunde""#), "{}", res.body);
    assert_eq!(client_names(&app, true).await, vec!["Kunde"]);
}

#[tokio::test]
async fn names_fold_case_outside_ascii_too() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for (path, first, second) in [
        ("/settings/clients", "Ørsta Kommune", "ørsta kommune"),
        ("/settings/clients", "Åse", "ÅSE"),
        ("/settings/tags", "Øvelse", "øvelse"),
        ("/settings/tags", "Ål", "ål"),
    ] {
        let res = alice.post(path, &[("name", first)]).await;
        assert!(is_see_other(&res), "{path} {first}: {}", res.body);
        let res = alice.post(path, &[("name", second)]).await;
        assert_eq!(
            res.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {second}"
        );
    }
    // The model says the same, also for padded names.
    let err = db(&app, |c| {
        Ok(clients::insert(c, now(), Actor::System, ORG_ID, "  åse  ").unwrap_err())
    })
    .await;
    assert!(matches!(err, NameError::Taken), "{err:?}");
    let err = db(&app, |c| {
        Ok(tags::insert(c, now(), Actor::System, ORG_ID, "ØVELSE").unwrap_err())
    })
    .await;
    assert!(matches!(err, NameError::Taken), "{err:?}");
    assert_eq!(client_names(&app, true).await.len(), 2);
    assert_eq!(tag_names(&app).await.len(), 2);
}

#[tokio::test]
async fn the_name_must_be_there_and_not_too_long() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for path in ["/settings/clients", "/settings/tags"] {
        let res = alice.post(path, &[("name", "   ")]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let long = "x".repeat(201);
        let res = alice.post(path, &[("name", long.as_str())]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let res = alice.post(path, &[]).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    }
    assert!(client_names(&app, true).await.is_empty());
    assert!(tag_names(&app).await.is_empty());
    // 200 characters, not bytes.
    let name = "ø".repeat(200);
    let res = alice
        .post("/settings/tags", &[("name", name.as_str())])
        .await;
    assert!(is_see_other(&res), "{}", res.body);
}

#[tokio::test]
async fn names_are_unique_per_organisation_only() {
    let (app, _) = app().await;
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO clients (id, org_id, name) VALUES (50, 2, 'Kommune');
         INSERT INTO tags (id, org_id, name) VALUES (60, 2, 'Felles')"
            .into(),
    )
    .await;
    // The other organisation's names do not count: the same names are free in
    // this one, and taken once used here.
    make_client(&app, "kommune").await;
    make_tag(&app, "FELLES").await;
    let err = db(&app, |c| {
        Ok(clients::insert(c, now(), Actor::System, ORG_ID, "KOMMUNE").unwrap_err())
    })
    .await;
    assert!(matches!(err, NameError::Taken), "{err:?}");
    assert_eq!(client_names(&app, true).await, ["kommune"]);
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_client_is_renamed_archived_and_audited() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let id = make_client(&app, "Kommune").await;
    db(&app, move |c| {
        let t = at("2026-12-11T10:00:00Z");
        let who = Actor::User(alice);
        // The same name changes nothing; another case is a change.
        clients::rename(c, t, who, ORG_ID, id, "Kommune").unwrap();
        clients::rename(c, t, who, ORG_ID, id, "  KOMMUNE ").unwrap();
        clients::set_archived(c, t, who, ORG_ID, id, true).unwrap();
        clients::set_archived(c, t, who, ORG_ID, id, true).unwrap();
        clients::set_archived(c, t, who, ORG_ID, id, false).unwrap();
        Ok(())
    })
    .await;
    let log = db(&app, move |c| for_subject(c, Subject::Client(id))).await;
    let actions: Vec<_> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "rename", "archive", "unarchive"]);
    assert_eq!(
        log[1].before,
        Some(json!({"name": "Kommune", "archived": false}))
    );
    assert_eq!(
        log[1].after,
        Some(json!({"name": "KOMMUNE", "archived": false}))
    );
    assert_eq!(log[1].at, at("2026-12-11T10:00:00Z"), "the app clock");
    assert_eq!(log[1].actor_user_id, Some(alice));
    assert_eq!(log[0].actor_user_id, None, "made by the system");
    let c: Client = db(&app, move |c| clients::get(c, ORG_ID, id))
        .await
        .unwrap();
    assert_eq!(c.name, "KOMMUNE");
    assert!(!c.archived);
}

#[tokio::test]
async fn renaming_onto_another_name_is_refused_and_leaves_no_trace() {
    let (app, _) = app().await;
    let a = make_client(&app, "Kommune").await;
    make_client(&app, "Fylke").await;
    let err = db(&app, move |c| {
        Ok(clients::rename(c, now(), Actor::System, ORG_ID, a, "fylke").unwrap_err())
    })
    .await;
    assert!(matches!(err, NameError::Taken), "{err:?}");
    let log = db(&app, move |c| for_subject(c, Subject::Client(a))).await;
    assert_eq!(log.len(), 1, "only the create");
    assert_eq!(client_names(&app, true).await, ["Fylke", "Kommune"]);
}

#[tokio::test]
async fn a_tag_is_renamed_and_deleted_and_audited() {
    let (app, _) = app().await;
    let id = make_tag(&app, "onsite").await;
    db(&app, move |c| {
        tags::rename(c, now(), Actor::System, ORG_ID, id, "på stedet").unwrap();
        tags::delete(c, now(), Actor::System, ORG_ID, id).unwrap();
        Ok(())
    })
    .await;
    let log = db(&app, move |c| for_subject(c, Subject::Tag(id))).await;
    let actions: Vec<_> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "rename", "delete"]);
    assert_eq!(log[2].before.as_ref().unwrap()["name"], "på stedet");
    assert!(log[2].after.is_none());
    assert!(tag_names(&app).await.is_empty());
    // A tag that is gone is not found.
    let err = db(&app, move |c| {
        Ok(tags::delete(c, now(), Actor::System, ORG_ID, id).unwrap_err())
    })
    .await;
    assert!(matches!(err, NameError::NotFound), "{err:?}");
}

#[tokio::test]
async fn lists_are_sorted_ignoring_case() {
    let (app, _) = app().await;
    for n in ["beta", "Alfa", "Charlie", "alfa2"] {
        make_tag(&app, n).await;
    }
    assert_eq!(tag_names(&app).await, ["Alfa", "alfa2", "beta", "Charlie"]);
}

// ---------------------------------------------------------------------------
// Other organisations and roles
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_client_or_tag_of_another_organisation_is_not_found() {
    let (app, _) = app().await;
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO clients (id, org_id, name) VALUES (50, 2, 'Fremmed');
         INSERT INTO tags (id, org_id, name) VALUES (60, 2, 'Fremmed')"
            .into(),
    )
    .await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    for (path, form) in [
        ("/settings/clients/50", vec![("name", "Tatt")]),
        ("/settings/clients/50/archive", vec![("archived", "true")]),
        ("/settings/tags/60", vec![("name", "Tatt")]),
        ("/settings/tags/60/delete", vec![]),
    ] {
        let res = alice.post(path, &form).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        app.count("SELECT COUNT(*) FROM clients WHERE name = 'Fremmed'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM tags WHERE name = 'Fremmed'")
            .await,
        1
    );
    // The model refuses them too, and the lists leave them out.
    assert!(db(&app, |c| clients::get(c, ORG_ID, 50)).await.is_none());
    assert!(db(&app, |c| tags::get(c, ORG_ID, 60)).await.is_none());
    let page = alice.get("/settings/clients").await;
    assert!(!page.body.contains("Fremmed"));
    let page = alice.get("/settings/tags").await;
    assert!(!page.body.contains("Fremmed"));
    // And a tag of the other organisation cannot go on a zone.
    let u = add_user(&app, "bob", "editor").await;
    let err = db(&app, move |c| {
        Ok(zones::insert(
            c,
            now(),
            Actor::User(u),
            u,
            &ZoneInput {
                tag_ids: vec![60],
                ..ZoneInput::new("Office")
            },
        )
        .unwrap_err())
    })
    .await;
    assert!(matches!(err, zones::ZoneError::UnknownTag), "{err:?}");
}

#[tokio::test]
async fn a_viewer_reads_and_an_editor_writes() {
    let (app, _) = app().await;
    let kunde = make_client(&app, "Kommune").await;
    let tag = make_tag(&app, "onsite").await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    for path in ["/settings/clients", "/settings/tags"] {
        let page = vera.get(path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(
            !page.body.contains("class=\"pf-add\""),
            "{path}: no add form for a viewer"
        );
        assert!(!page.body.contains("pf-rename"), "{path}");
    }
    for (path, form) in [
        ("/settings/clients".to_string(), vec![("name", "Ny")]),
        (
            format!("/settings/clients/{kunde}"),
            vec![("name", "Endret")],
        ),
        (
            format!("/settings/clients/{kunde}/archive"),
            vec![("archived", "true")],
        ),
        ("/settings/tags".to_string(), vec![("name", "Ny")]),
        (format!("/settings/tags/{tag}"), vec![("name", "Endret")]),
        (format!("/settings/tags/{tag}/delete"), vec![]),
    ] {
        let res = vera.post(&path, &form).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(client_names(&app, true).await, ["Kommune"]);
    assert_eq!(tag_names(&app).await, ["onsite"]);
    // An editor who is not an administrator manages both.
    let mut eve = Web::new(&app, "eve", "editor").await;
    let res = eve.post("/settings/tags", &[("name", "Ny")]).await;
    assert!(is_see_other(&res), "{}", res.body);
    let res = eve
        .post(
            &format!("/settings/clients/{kunde}"),
            &[("name", "Kommunen")],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(client_names(&app, true).await, ["Kommunen"]);
}

#[tokio::test]
async fn signed_out_visitors_are_sent_to_sign_in() {
    let (app, _) = app().await;
    let mut anon = Web::anonymous(&app);
    for path in ["/settings/clients", "/settings/tags"] {
        let res = anon.get(path).await;
        assert_ne!(res.status, StatusCode::OK, "{path}");
        assert!(!res.body.contains("pf-listcard"), "{path}");
    }
}

// ---------------------------------------------------------------------------
// The pages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_pages_work_and_speak_both_languages() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for path in ["/settings/clients", "/settings/tags"] {
        let res = alice.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
    }
    let en = alice.get("/settings/tags").await;
    assert!(en.body.contains("Add tag"), "{}", en.body);
    // The side menu lists them for everyone, after Projects.
    let page = alice.get("/").await;
    let projects = page.body.find(r#"href="/settings/projects""#).unwrap();
    let clients = page.body.find(r#"href="/settings/clients""#).unwrap();
    let tags = page.body.find(r#"href="/settings/tags""#).unwrap();
    assert!(projects < clients && clients < tags);
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let nb = alice.get("/settings/tags").await;
    assert!(nb.body.contains("Legg til stikkord"), "{}", nb.body);
    let nb = alice.get("/settings/clients").await;
    assert!(nb.body.contains("Legg til kunde"), "{}", nb.body);
}

#[tokio::test]
async fn names_are_shown_escaped_and_rename_errors_keep_what_was_typed() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post("/settings/tags", &[("name", "<script>x</script>")])
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    let page = alice.get("/settings/tags").await;
    assert!(!page.body.contains("<script>x</script>"), "{}", page.body);
    assert!(page.body.contains("&#60;script&#62;"), "{}", page.body);
    let a = make_tag(&app, "alfa").await;
    make_tag(&app, "beta").await;
    let res = alice
        .post(&format!("/settings/tags/{a}"), &[("name", "BETA")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains(r#"value="BETA""#), "{}", res.body);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM tags WHERE name = 'alfa'")
            .await,
        1
    );
}

#[tokio::test]
async fn archived_clients_are_listed_on_request_and_leave_the_project_form() {
    let (app, _) = app().await;
    make_client(&app, "Aktiv").await;
    let b = make_client(&app, "Gammel").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            &format!("/settings/clients/{b}/archive"),
            &[("archived", "true")],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(client_names(&app, false).await, ["Aktiv"]);
    // (The page after the change greets with the name, so look at the rows.)
    let page = alice.get("/settings/clients").await;
    assert!(page.body.contains(r#"value="Aktiv""#), "{}", page.body);
    assert!(!page.body.contains(r#"value="Gammel""#), "{}", page.body);
    let page = alice.get("/settings/clients?archived=1").await;
    assert!(page.body.contains(r#"value="Gammel""#), "{}", page.body);
    let form = alice.get("/settings/projects/new").await;
    assert!(form.body.contains("Aktiv") && !form.body.contains("Gammel"));
    // Restoring brings it back.
    let res = alice
        .post(
            &format!("/settings/clients/{b}/archive"),
            &[("archived", "false")],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(client_names(&app, false).await, ["Aktiv", "Gammel"]);
}

#[tokio::test]
async fn project_shows_client() {
    let (app, _) = app().await;
    let kunde = make_client(&app, "Kommune").await;
    make_project(&app, "Praksis", Some(kunde)).await;
    make_project(&app, "Kurs", None).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let list = alice.get("/settings/projects").await;
    assert!(
        list.body.contains("Praksis") && list.body.contains("Kommune"),
        "{}",
        list.body
    );
    // The pickers tell projects apart by their client.
    let form = alice.get("/entries/new").await;
    assert!(form.body.contains("Praksis (Kommune)"), "{}", form.body);
    assert!(form.body.contains(">Kurs<"), "{}", form.body);
    let page = alice.get("/").await;
    assert!(page.body.contains("Praksis (Kommune)"), "{}", page.body);
    // The client list counts the projects.
    let page = alice.get("/settings/clients").await;
    assert!(page.body.contains(r#"class="num">1<"#), "{}", page.body);
}

// ---------------------------------------------------------------------------
// Tags on entries
// ---------------------------------------------------------------------------

async fn add_entry(web: &mut Web<'_>, day: &str, extra: &[(&str, &str)]) -> Res {
    let mut form = vec![("date", day), ("start", "08:00"), ("end", "12:00")];
    form.extend_from_slice(extra);
    web.post("/entries/new", &form).await
}

async fn entry_tag_ids(app: &App, id: i64) -> Vec<i64> {
    db(app, move |c| punctual_puffin::entries::tag_ids(c, id)).await
}

#[tokio::test]
async fn tags_on_entry_roundtrip() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let morning = make_tag(&app, "morning").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    // The form offers the tags, none ticked.
    let form = alice.get("/entries/new").await;
    assert!(form.body.contains(r#"name="tag_id""#), "{}", form.body);
    assert!(form.body.contains("onsite") && form.body.contains("morning"));
    assert!(!form.body.contains(" checked"), "{}", form.body);
    let (o, m) = (onsite.to_string(), morning.to_string());
    let res = add_entry(
        &mut alice,
        "2026-12-10",
        &[("tags", "1"), ("tag_id", &o), ("tag_id", &m)],
    )
    .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![onsite, morning]);
    // The edit page shows them ticked, the week list shows them as badges.
    let edit = alice.get("/entries/1").await;
    assert_eq!(edit.body.matches(" checked").count(), 2, "{}", edit.body);
    let week = alice.get("/entries?week=2026-W50").await;
    assert!(
        week.body.contains(r#"pf-badge-tag">onsite<"#),
        "{}",
        week.body
    );
    assert!(week.body.contains(r#"pf-badge-tag">morning<"#));
    let today = alice.get("/").await;
    assert_eq!(today.status, StatusCode::OK);
    // A save that lists the tags replaces them.
    let res = alice
        .post(
            "/entries/1",
            &[
                ("date", "2026-12-10"),
                ("start", "08:00"),
                ("end", "12:00"),
                ("tags", "1"),
                ("tag_id", &m),
            ],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![morning]);
    // A save that does not list them (a program's post) leaves them alone.
    let res = alice
        .post(
            "/entries/1",
            &[("date", "2026-12-10"), ("start", "08:00"), ("end", "13:00")],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![morning]);
    // Listing none clears them.
    let res = alice
        .post(
            "/entries/1",
            &[
                ("date", "2026-12-10"),
                ("start", "08:00"),
                ("end", "13:00"),
                ("tags", "1"),
            ],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert!(entry_tag_ids(&app, 1).await.is_empty());
    // The changes are in the entry's audit log with the tags.
    let log = db(&app, |c| for_subject(c, Subject::Entry(1))).await;
    assert_eq!(
        log.last().unwrap().before.as_ref().unwrap()["tag_ids"],
        json!([morning])
    );
}

#[tokio::test]
async fn an_unknown_tag_is_a_422_and_keeps_the_form() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let o = onsite.to_string();
    for bad in ["999", "abc"] {
        let res = add_entry(
            &mut alice,
            "2026-12-10",
            &[("tags", "1"), ("tag_id", &o), ("tag_id", bad)],
        )
        .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        // The tag that was ticked stays ticked.
        assert!(res.body.contains(" checked"), "{}", res.body);
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}

#[tokio::test]
async fn deleting_tag_keeps_entries() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let other = make_tag(&app, "other").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let (o, p) = (onsite.to_string(), other.to_string());
    let res = add_entry(
        &mut alice,
        "2026-12-10",
        &[("tags", "1"), ("tag_id", &o), ("tag_id", &p)],
    )
    .await;
    assert!(is_see_other(&res), "{}", res.body);
    let uid: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM users WHERE username = 'alice'", [], |r| {
            r.get(0)
        })
    })
    .await;
    db(&app, move |c| {
        zones::insert(
            c,
            now(),
            Actor::User(uid),
            uid,
            &ZoneInput {
                tag_ids: vec![onsite, other],
                ..ZoneInput::new("Office")
            },
        )
        .unwrap();
        Ok(())
    })
    .await;
    let res = alice
        .post(&format!("/settings/tags/{onsite}/delete"), &[])
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 1);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![other]);
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 1);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM zone_tags WHERE tag_id = 1")
            .await,
        0
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_tags").await, 1);
    let log = db(&app, move |c| for_subject(c, Subject::Tag(onsite))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "delete");
    assert_eq!(last.before.as_ref().unwrap()["entries"], 1);
    assert_eq!(last.before.as_ref().unwrap()["zones"], 1);
    // The week list still works and shows what is left.
    let week = alice.get("/entries?week=2026-W50").await;
    assert!(week.body.contains(r#"pf-badge-tag">other<"#));
    assert!(!week.body.contains(">onsite<"));
    // The tags page counts the entries.
    let page = alice.get("/settings/tags").await;
    assert!(page.body.contains(r#"class="num">1<"#), "{}", page.body);
}

#[tokio::test]
async fn tags_can_be_set_on_a_running_entry() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice.post("/timer/start", &[]).await;
    assert!(is_see_other(&res), "{}", res.body);
    let o = onsite.to_string();
    // The timer started at the app clock's 10:00 Oslo time.
    let res = alice
        .post(
            "/entries/1",
            &[
                ("date", "2026-12-11"),
                ("start", "10:00"),
                ("tags", "1"),
                ("tag_id", &o),
            ],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![onsite]);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at IS NULL")
            .await,
        1,
        "still running"
    );
}

// ---------------------------------------------------------------------------
// Filters on the week list
// ---------------------------------------------------------------------------

/// Three entries on Thursday 10 December: `Praksis` (client `Kommune`) tagged
/// `onsite`, `Kurs` (no client) tagged `morning`, and one with neither a
/// project nor a tag. Returns (praksis, kurs, client, onsite, morning).
async fn three_entries(web: &mut Web<'_>, app: &App) -> (i64, i64, i64, i64, i64) {
    let kunde = make_client(app, "Kommune").await;
    let praksis = make_project(app, "Praksis", Some(kunde)).await;
    let kurs = make_project(app, "Kurs", None).await;
    let onsite = make_tag(app, "onsite").await;
    let morning = make_tag(app, "morning").await;
    let (p, k, o, m) = (
        praksis.to_string(),
        kurs.to_string(),
        onsite.to_string(),
        morning.to_string(),
    );
    for form in [
        vec![
            ("project_id", p.as_str()),
            ("description", "A-oppf"),
            ("tags", "1"),
            ("tag_id", o.as_str()),
        ],
        vec![
            ("project_id", k.as_str()),
            ("description", "B-oppf"),
            ("tags", "1"),
            ("tag_id", m.as_str()),
        ],
        vec![("description", "C-oppf")],
    ] {
        let res = add_entry(web, "2026-12-10", &form).await;
        assert!(is_see_other(&res), "{}", res.body);
    }
    (praksis, kurs, kunde, onsite, morning)
}

fn shown(res: &Res) -> Vec<&'static str> {
    ["A-oppf", "B-oppf", "C-oppf"]
        .into_iter()
        .filter(|d| res.body.contains(d))
        .collect()
}

#[tokio::test]
async fn filter_by_tag() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let (_, _, _, onsite, morning) = three_entries(&mut alice, &app).await;
    let all = alice.get("/entries?week=2026-W50").await;
    assert_eq!(shown(&all), ["A-oppf", "B-oppf", "C-oppf"]);
    let res = alice
        .get(&format!("/entries?week=2026-W50&tag={onsite}"))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(shown(&res), ["A-oppf"]);
    let res = alice.get(&format!("/entries?tag={morning}")).await;
    assert_eq!(shown(&res), ["B-oppf"]);
    // The filter is kept by the week links and says so.
    assert!(
        res.body
            .contains(&format!("week=2026-W49&#38;tag={morning}")),
        "{}",
        res.body
    );
    assert!(res.body.contains("The list is filtered"), "{}", res.body);
    // The selected option is marked and there is a way out.
    assert!(
        res.body
            .contains(&format!(r#"<option value="{morning}" selected>"#)),
        "{}",
        res.body
    );
    assert!(res.body.contains(r#"href="/entries?week=2026-W50""#));
    // Empty values (the form's "all") mean no filter.
    let res = alice
        .get("/entries?week=2026-W50&tag=&project=&client=")
        .await;
    assert_eq!(shown(&res), ["A-oppf", "B-oppf", "C-oppf"]);
    // A tag nobody has shows nothing; a value that is no number is a 404.
    let res = alice.get("/entries?week=2026-W50&tag=999").await;
    assert!(shown(&res).is_empty());
    for bad in ["tag=abc", "project=x", "client=1.5"] {
        let res = alice.get(&format!("/entries?week=2026-W50&{bad}")).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{bad}");
    }
}

#[tokio::test]
async fn filter_by_project_and_client() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let (praksis, kurs, kunde, onsite, morning) = three_entries(&mut alice, &app).await;
    let res = alice
        .get(&format!("/entries?week=2026-W50&project={kurs}"))
        .await;
    assert_eq!(shown(&res), ["B-oppf"]);
    let res = alice
        .get(&format!("/entries?week=2026-W50&client={kunde}"))
        .await;
    assert_eq!(shown(&res), ["A-oppf"]);
    // Filters combine: all of them must hold.
    let res = alice
        .get(&format!(
            "/entries?week=2026-W50&client={kunde}&project={praksis}&tag={onsite}"
        ))
        .await;
    assert_eq!(shown(&res), ["A-oppf"]);
    let res = alice
        .get(&format!(
            "/entries?week=2026-W50&client={kunde}&tag={morning}"
        ))
        .await;
    assert!(shown(&res).is_empty());
    // The totals are those of the whole week.
    let all = alice.get("/entries?week=2026-W50").await;
    let filtered = alice
        .get(&format!("/entries?week=2026-W50&project={kurs}"))
        .await;
    let strip = |r: &Res| {
        r.body
            .split("pf-strip-title")
            .nth(1)
            .unwrap()
            .split("pf-day")
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(strip(&all), strip(&filtered));
}

#[tokio::test]
async fn the_filter_bar_is_left_out_when_there_is_nothing_to_filter_on() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let page = alice.get("/entries").await;
    assert!(!page.body.contains("pf-filter"), "{}", page.body);
    make_tag(&app, "onsite").await;
    let page = alice.get("/entries").await;
    assert!(page.body.contains("pf-filter"));
    assert!(page.body.contains(r#"name="tag""#));
    assert!(!page.body.contains(r#"name="client""#));
}

#[tokio::test]
async fn an_administrator_filters_another_persons_week() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let (_, _, _, onsite, _) = three_entries(&mut alice, &app).await;
    let mut ada = Web::new(&app, "ada", "admin").await;
    let res = ada
        .get(&format!("/entries?week=2026-W50&user=1&tag={onsite}"))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(shown(&res), ["A-oppf"]);
    // The links stay on the person and keep the filter; the form keeps the
    // person too.
    assert!(
        res.body
            .contains(&format!("week=2026-W49&#38;user=1&#38;tag={onsite}")),
        "{}",
        res.body
    );
    assert!(
        res.body
            .contains(r#"<input type="hidden" name="user" value="1">"#)
    );
}

// ---------------------------------------------------------------------------
// Tags on zones
// ---------------------------------------------------------------------------

fn zone_form<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut form = vec![
        ("name", "Office"),
        ("enter_delay_min", "3"),
        ("leave_grace_min", "10"),
        ("max_open_h", "12"),
        ("close_at_midnight", "true"),
        ("active", "true"),
    ];
    form.extend_from_slice(extra);
    form
}

async fn zone_tags(app: &App, id: i64) -> Vec<i64> {
    db(app, move |c| zones::get(c, id)).await.unwrap().tag_ids
}

#[tokio::test]
async fn the_zone_form_picks_tags() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let morning = make_tag(&app, "morning").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let form = alice.get("/zones/new").await;
    assert!(form.body.contains(r#"name="tag_id""#), "{}", form.body);
    let (o, m) = (onsite.to_string(), morning.to_string());
    let (o, m) = (o.as_str(), m.as_str());
    let res = alice
        .post("/zones/new", &zone_form(&[("tags", "1"), ("tag_id", o)]))
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(zone_tags(&app, 1).await, vec![onsite]);
    // The edit page ticks the tag (and the two switches).
    let edit = alice.get("/zones/1").await;
    assert_eq!(edit.body.matches(" checked").count(), 3, "{}", edit.body);
    // A save that does not list the tags leaves them; one that does replaces
    // them.
    let res = alice.post("/zones/1", &zone_form(&[])).await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(zone_tags(&app, 1).await, vec![onsite]);
    let res = alice
        .post("/zones/1", &zone_form(&[("tags", "1"), ("tag_id", m)]))
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    assert_eq!(zone_tags(&app, 1).await, vec![morning]);
    // An unknown tag is the person's mistake and changes nothing; the tag
    // that was ticked stays ticked in the form.
    let res = alice
        .post(
            "/zones/1",
            &zone_form(&[("tags", "1"), ("tag_id", m), ("tag_id", "999")]),
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(zone_tags(&app, 1).await, vec![morning]);
    // Listing none takes them all off.
    let res = alice.post("/zones/1", &zone_form(&[("tags", "1")])).await;
    assert!(is_see_other(&res), "{}", res.body);
    assert!(zone_tags(&app, 1).await.is_empty());
}

#[tokio::test]
async fn zone_tags_copied_to_zone_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let onsite = make_tag(&app, "onsite").await;
    let praksis = make_project(&app, "Praksis", None).await;
    let zone = db(&app, move |c| {
        let id = zones::insert(
            c,
            now(),
            Actor::User(alice),
            alice,
            &ZoneInput {
                project_id: Some(praksis),
                tag_ids: vec![onsite],
                ..ZoneInput::new("Office")
            },
        )
        .unwrap();
        Ok(zones::get(c, id)?.unwrap())
    })
    .await;
    let key = db(&app, move |c| {
        Ok(keys::create(c, now(), Actor::User(alice), alice, HookKind::Zone, "HA")?.key)
    })
    .await;
    let send = |kind: &'static str, when: &'static str| {
        let body = json!({ "zone": zone.public_id, "event": kind, "at": when }).to_string();
        let (app, key) = (&app, key.clone());
        async move {
            app.send(
                Request::post("/api/hooks/ha")
                    .header(header::AUTHORIZATION, format!("Bearer {key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
        }
    };
    clock.set(at("2026-12-11T09:00:05Z"));
    let res = send("enter", "2026-12-11T09:00:00Z").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    clock.set(at("2026-12-11T09:30:05Z"));
    let res = send("leave", "2026-12-11T09:30:00Z").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    clock.set(at("2026-12-11T09:45:00Z"));
    ticker::tick(&app.puffin).await.unwrap();
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'zone'")
            .await,
        1
    );
    assert_eq!(entry_tag_ids(&app, 1).await, vec![onsite]);
    // The tag shows on the entry in the week list and filters it.
    let mut web = Web::anonymous(&app);
    let res = web
        .post(
            "/login",
            &[("username", "alice"), ("password", common::PASSWORD)],
        )
        .await;
    assert!(is_see_other(&res), "{}", res.body);
    let week = web
        .get(&format!("/entries?week=2026-W50&tag={onsite}"))
        .await;
    assert!(
        week.body.contains(r#"pf-badge-tag">onsite<"#),
        "{}",
        week.body
    );
}

// ---------------------------------------------------------------------------
// The schema
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_schema_enforces_the_key_and_fills_a_missing_one() {
    let (app, _) = app().await;
    // A row inserted without a key (SQL by hand) gets the lowered name, so a
    // second one in another case is refused.
    app.exec(
        "INSERT INTO clients (org_id, name) VALUES (1, 'Kommune');
         INSERT INTO tags (org_id, name) VALUES (1, 'OnSite')"
            .into(),
    )
    .await;
    let key: String = db(&app, |c| {
        c.query_row("SELECT name_key FROM clients", [], |r| r.get(0))
    })
    .await;
    assert_eq!(key, "kommune");
    let key: String = db(&app, |c| {
        c.query_row("SELECT name_key FROM tags", [], |r| r.get(0))
    })
    .await;
    assert_eq!(key, "onsite");
    // Two names that differ only outside ASCII, with their keys as the
    // model writes them: the index refuses the second.
    let err = db(&app, |c| {
        c.execute(
            "INSERT INTO tags (org_id, name, name_key) VALUES (1, 'Øl', 'øl')",
            [],
        )?;
        Ok(c.execute(
            "INSERT INTO tags (org_id, name, name_key) VALUES (1, 'øl', 'øl')",
            [],
        )
        .unwrap_err()
        .to_string())
    })
    .await;
    assert!(err.contains("UNIQUE"), "{err}");
}

// ---------------------------------------------------------------------------
// Names in every script, and what a name may contain
// ---------------------------------------------------------------------------

async fn stored_names(app: &App, table: &'static str) -> Vec<String> {
    db(app, move |c| {
        let mut stmt = c.prepare(&format!("SELECT name FROM {table} ORDER BY id"))?;
        stmt.query_map([], |r| r.get(0))?.collect()
    })
    .await
}

#[tokio::test]
async fn names_are_compared_with_full_case_folding_and_normalisation() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for (path, first, second) in [
        ("/settings/tags", "Straße", "STRASSE"),
        ("/settings/clients", "Straße", "strasse"),
        // A composed Å and an A with a combining ring.
        ("/settings/tags", "\u{C5}se", "A\u{30A}se"),
        ("/settings/clients", "A\u{30A}rhus", "\u{E5}RHUS"),
        ("/settings/tags", "ΟΔΟΣ", "οδος"),
    ] {
        let res = alice.post(path, &[("name", first)]).await;
        assert!(is_see_other(&res), "{path} {first}: {}", res.body);
        let res = alice.post(path, &[("name", second)]).await;
        assert_eq!(
            res.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {second:?} after {first:?}"
        );
    }
    // The name is stored composed, whichever way it was typed.
    assert_eq!(
        stored_names(&app, "clients").await,
        ["Straße", "\u{C5}rhus"]
    );
    assert_eq!(
        stored_names(&app, "tags").await,
        ["Straße", "\u{C5}se", "ΟΔΟΣ"]
    );
    // Other names that merely look alike stay different.
    let res = alice.post("/settings/tags", &[("name", "Ase")]).await;
    assert!(is_see_other(&res), "{}", res.body);
}

#[tokio::test]
async fn invisible_and_control_characters_are_refused_with_a_message() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for path in ["/settings/clients", "/settings/tags"] {
        for bad in [
            "x\u{200B}",
            "a\u{200D}b",
            "\u{202E}evil",
            "a\u{2066}b",
            "line\nbreak",
            "nul\u{0}",
            "\u{FEFF}",
        ] {
            let res = alice.post(path, &[("name", bad)]).await;
            assert_eq!(
                res.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path} {bad:?}"
            );
            assert!(
                res.body.contains("invisible characters"),
                "{path} {bad:?}: {}",
                res.body
            );
        }
    }
    assert!(stored_names(&app, "clients").await.is_empty());
    assert!(stored_names(&app, "tags").await.is_empty());
    // The same for a rename; the old name stays.
    let id = make_tag(&app, "alfa").await;
    let res = alice
        .post(
            &format!("/settings/tags/{id}"),
            &[("name", "al\u{200B}fa2")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(stored_names(&app, "tags").await, ["alfa"]);
    // And in Norwegian.
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let res = alice.post("/settings/tags", &[("name", "x\u{200B}")]).await;
    assert!(res.body.contains("usynlige tegn"), "{}", res.body);
}

// ---------------------------------------------------------------------------
// Accessibility of the list pages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn row_buttons_name_their_row_and_errors_are_tied_to_the_field() {
    let (app, _) = app().await;
    let a = make_tag(&app, "alfa").await;
    make_tag(&app, "beta").await;
    make_client(&app, "Kommune").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let page = alice.get("/settings/tags").await;
    for want in ["aria-label=\"Save “alfa”\"", "aria-label=\"Delete “beta”\""] {
        assert!(page.body.contains(want), "{want}: {}", page.body);
    }
    let page = alice.get("/settings/clients").await;
    for want in [
        "aria-label=\"Save “Kommune”\"",
        "aria-label=\"Archive “Kommune”\"",
    ] {
        assert!(page.body.contains(want), "{want}: {}", page.body);
    }
    assert!(!page.body.contains("aria-invalid"), "no error, no mark");
    // A refused rename marks the row's own field, not the add field.
    let res = alice
        .post(&format!("/settings/tags/{a}"), &[("name", "BETA")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res.body.matches("aria-invalid=\"true\"").count(), 1);
    assert!(res.body.contains(r#"id="list-error""#), "{}", res.body);
    let field = res
        .body
        .split(r#"id="f-name-1""#)
        .nth(1)
        .and_then(|s| s.split('>').next())
        .unwrap();
    assert!(
        field.contains(r#"aria-invalid="true" aria-describedby="list-error""#),
        "{field}"
    );
    // A refused add marks the add field.
    let res = alice.post("/settings/tags", &[("name", "beta")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    let field = res
        .body
        .split(r#"id="f-name-new""#)
        .nth(1)
        .and_then(|s| s.split('>').next())
        .unwrap();
    assert!(field.contains(r#"aria-invalid="true""#), "{field}");
}

#[tokio::test]
async fn a_filter_that_matches_nothing_says_so() {
    let (app, _) = app().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let (_, _, _, onsite, _) = three_entries(&mut alice, &app).await;
    let none = alice.get("/entries?week=2026-W50&tag=999").await;
    assert!(
        none.body.contains("No entries match the filter."),
        "{}",
        none.body
    );
    assert!(none.body.contains("not only those shown"), "{}", none.body);
    let some = alice
        .get(&format!("/entries?week=2026-W50&tag={onsite}"))
        .await;
    assert!(!some.body.contains("No entries match"), "{}", some.body);
    let all = alice.get("/entries?week=2026-W50").await;
    assert!(!all.body.contains("No entries match"));
    assert!(!all.body.contains("The list is filtered"));
}

// ---------------------------------------------------------------------------
// A tag of another organisation, and a viewer, over HTTP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_tag_of_another_organisation_cannot_be_put_on_anything() {
    let (app, _) = app().await;
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO tags (id, org_id, name) VALUES (60, 2, 'Fremmed')"
            .into(),
    )
    .await;
    let own = make_tag(&app, "onsite").await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    // A new entry: refused, nothing made, and the ticked own tag stays ticked.
    let o = own.to_string();
    let res = add_entry(
        &mut alice,
        "2026-12-10",
        &[("tags", "1"), ("tag_id", &o), ("tag_id", "60")],
    )
    .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // An existing entry: refused, tags unchanged.
    let res = add_entry(&mut alice, "2026-12-10", &[("tags", "1"), ("tag_id", &o)]).await;
    assert!(is_see_other(&res), "{}", res.body);
    let res = alice
        .post(
            "/entries/1",
            &[
                ("date", "2026-12-10"),
                ("start", "08:00"),
                ("end", "12:00"),
                ("tags", "1"),
                ("tag_id", "60"),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(entry_tag_ids(&app, 1).await, vec![own]);
    // A zone: refused, none made.
    let res = alice
        .post("/zones/new", &zone_form(&[("tags", "1"), ("tag_id", "60")]))
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
    // The picker and the filter bar do not offer it; asking for it lists
    // nothing and shows no entry.
    let form = alice.get("/entries/new").await;
    assert!(!form.body.contains("Fremmed"), "{}", form.body);
    let week = alice.get("/entries?week=2026-W50&tag=60").await;
    assert_eq!(week.status, StatusCode::OK);
    assert!(!week.body.contains("Fremmed"));
    assert!(week.body.contains("No entries match the filter."));
}

#[tokio::test]
async fn a_viewer_cannot_change_tags_on_an_entry() {
    let (app, _) = app().await;
    let onsite = make_tag(&app, "onsite").await;
    let mut vera = Web::new(&app, "vera", "viewer").await;
    let vera_id: i64 = db(&app, |c| {
        c.query_row("SELECT id FROM users WHERE username = 'vera'", [], |r| {
            r.get(0)
        })
    })
    .await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {vera_id}, '2026-12-10T07:00:00Z', '2026-12-10T11:00:00Z', 'manual')"
    ))
    .await;
    let o = onsite.to_string();
    let res = vera
        .post(
            "/entries/1",
            &[
                ("date", "2026-12-10"),
                ("start", "08:00"),
                ("end", "12:00"),
                ("tags", "1"),
                ("tag_id", &o),
            ],
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    let res = add_entry(&mut vera, "2026-12-10", &[("tags", "1"), ("tag_id", &o)]).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    let res = vera
        .post("/zones/new", &zone_form(&[("tags", "1"), ("tag_id", &o)]))
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert!(entry_tag_ids(&app, 1).await.is_empty());
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
    // A viewer still reads the entry with its tags.
    let page = vera.get("/entries/1").await;
    assert_eq!(page.status, StatusCode::OK);
}
