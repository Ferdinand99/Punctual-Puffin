//! Projects: the model (create, change, archive, pin, audit) and the pages
//! under Settings and the pin button.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{App, Web, add_user};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::ManualClock;
use punctual_puffin::org::DEFAULT_ORG_ID as ORG_ID;
use punctual_puffin::projects::{
    self, Project, ProjectError, ProjectInput, get, insert, list, pin, pinned, set_archived, update,
};
use rusqlite::Connection;
use serde_json::json;

fn t0() -> jiff::Timestamp {
    "2026-12-11T10:00:00Z".parse().unwrap()
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

fn input(name: &str) -> ProjectInput {
    ProjectInput {
        name: name.into(),
        color: "slate".into(),
        client_id: None,
        counts_toward_target: true,
    }
}

async fn make(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        Ok(insert(c, t0(), Actor::System, ORG_ID, &input(name)).unwrap())
    })
    .await
}

async fn by_name(app: &App, name: &'static str) -> Project {
    db(app, move |c| {
        Ok(list(c, ORG_ID, true)?
            .into_iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("no project {name}")))
    })
    .await
}

#[tokio::test]
async fn member_creates_project_counting_by_default() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post("/settings/projects/new", &[("name", "Hjemmearbeid")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/settings/projects");
    let p = by_name(&app, "Hjemmearbeid").await;
    assert!(p.counts_toward_target);
    assert_eq!(p.color, "slate");
    assert!(!p.archived);
    assert_eq!(p.org_id, ORG_ID);
}

#[tokio::test]
async fn the_form_can_create_a_project_that_does_not_count() {
    // A browser sends nothing for an unchecked switch; the form's hidden
    // field says "false" first and the switch says "true" after it.
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post(
            "/settings/projects/new",
            &[
                ("name", "Annet"),
                ("color", "red"),
                ("counts_toward_target", "false"),
            ],
        )
        .await;
    alice
        .post(
            "/settings/projects/new",
            &[
                ("name", "Praksis"),
                ("counts_toward_target", "false"),
                ("counts_toward_target", "true"),
            ],
        )
        .await;
    let annet = by_name(&app, "Annet").await;
    assert!(!annet.counts_toward_target);
    assert_eq!(annet.color, "red");
    assert!(by_name(&app, "Praksis").await.counts_toward_target);
}

#[tokio::test]
async fn counts_flag_can_be_turned_off_and_is_audited() {
    let clock = Arc::new(ManualClock::new(t0()));
    let app = App::with_clock(clock.clone()).await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    alice
        .post("/settings/projects/new", &[("name", "Kurs")])
        .await;
    let p = by_name(&app, "Kurs").await;
    clock.set("2026-12-12T08:30:00Z".parse().unwrap());
    let res = alice
        .post(
            &format!("/settings/projects/{}", p.id),
            &[("name", "Kurs"), ("color", "blue")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let p = by_name(&app, "Kurs").await;
    assert!(!p.counts_toward_target);
    assert_eq!(p.color, "blue");

    let id = p.id;
    let log = db(&app, move |c| for_subject(c, Subject::Project(id))).await;
    assert_eq!(
        log.iter().map(|r| r.action.as_str()).collect::<Vec<_>>(),
        ["create", "update"]
    );
    let update = &log[1];
    assert_eq!(update.at, "2026-12-12T08:30:00Z".parse().unwrap());
    assert!(update.actor_user_id.is_some());
    assert_eq!(
        update.before.as_ref().unwrap()["counts_toward_target"],
        json!(true)
    );
    assert_eq!(
        update.after.as_ref().unwrap()["counts_toward_target"],
        json!(false)
    );
    assert_eq!(update.before.as_ref().unwrap()["color"], json!("slate"));
    assert_eq!(update.after.as_ref().unwrap()["color"], json!("blue"));
    // The row of the create carries the clock's time, not the wall clock.
    assert_eq!(log[0].at, t0());
}

#[tokio::test]
async fn empty_or_long_name_rejected() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post("/settings/projects/new", &[("name", "   ")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        res.body.contains("Enter a name for the project."),
        "{}",
        res.body
    );

    let long = "x".repeat(201);
    let res = alice
        .post("/settings/projects/new", &[("name", long.as_str())])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(res.body.contains("at most 200 characters"), "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 0);

    // 200 characters are fine, counted as characters rather than bytes.
    let ok = "ø".repeat(200);
    let res = alice
        .post("/settings/projects/new", &[("name", ok.as_str())])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 1);
}

#[tokio::test]
async fn editing_checks_the_input_too() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Praksis").await;
    let path = format!("/settings/projects/{id}");
    let res = alice.post(&path, &[("name", "")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    let res = alice
        .post(&path, &[("name", "Praksis"), ("color", "chartreuse")])
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        res.body.contains("Pick one of the colours."),
        "{}",
        res.body
    );
    // Nothing changed and nothing was logged beyond the create.
    assert_eq!(by_name(&app, "Praksis").await.color, "slate");
    let log = db(&app, move |c| for_subject(c, Subject::Project(id))).await;
    assert_eq!(log.len(), 1);
}

#[tokio::test]
async fn unknown_client_is_rejected_and_a_known_one_is_kept() {
    let app = App::new().await;
    app.exec("INSERT INTO clients (id, org_id, name) VALUES (7, 1, 'Kommune')".into())
        .await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("client_id", "99")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    let res = alice
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("client_id", "7")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(by_name(&app, "Kurs").await.client_id, Some(7));
    // The list shows the client's name, and the form offers it.
    let list = alice.get("/settings/projects").await;
    assert!(list.body.contains("Kommune"), "{}", list.body);
    let form = alice.get("/settings/projects/new").await;
    assert!(form.body.contains("Kommune"), "{}", form.body);
}

#[tokio::test]
async fn archived_hidden_from_pickers() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "editor").await;
    let a = make(&app, "Praksis").await;
    make(&app, "Kurs").await;
    db(&app, move |c| {
        set_archived(c, t0(), Actor::User(alice), ORG_ID, a, true).unwrap();
        Ok(())
    })
    .await;
    let (open, all) = db(&app, |c| {
        Ok((list(c, ORG_ID, false)?, list(c, ORG_ID, true)?))
    })
    .await;
    assert_eq!(
        open.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["Kurs"]
    );
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|p| p.id == a && p.archived));
    // Bringing it back is audited too.
    db(&app, move |c| {
        set_archived(c, t0(), Actor::User(alice), ORG_ID, a, false).unwrap();
        Ok(())
    })
    .await;
    let log = db(&app, move |c| for_subject(c, Subject::Project(a))).await;
    assert_eq!(
        log.iter().map(|r| r.action.as_str()).collect::<Vec<_>>(),
        ["create", "archive", "unarchive"]
    );
    assert_eq!(list_len(&app, false).await, 2);
}

async fn list_len(app: &App, archived: bool) -> usize {
    db(app, move |c| Ok(list(c, ORG_ID, archived)?.len())).await
}

#[tokio::test]
async fn archive_and_restore_through_the_pages() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Praksis").await;
    let res = alice
        .post(
            &format!("/settings/projects/{id}/archive"),
            &[("archived", "true")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(by_name(&app, "Praksis").await.archived);
    // Hidden in the list unless asked for.
    let plain = alice.get("/settings/projects").await;
    // (The flash message of the redirect names it, so look for its row.)
    assert!(!plain.body.contains("pf-dot-slate"), "{}", plain.body);
    assert!(plain.body.contains("Show archived projects"));
    let all = alice.get("/settings/projects?archived=1").await;
    assert!(all.body.contains("pf-dot-slate"), "{}", all.body);
    let res = alice
        .post(
            &format!("/settings/projects/{id}/archive"),
            &[("archived", "false")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(!by_name(&app, "Praksis").await.archived);
}

#[tokio::test]
async fn pin_and_unpin() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    let home = make(&app, "Hjemmearbeid").await;
    let kurs = make(&app, "Kurs").await;
    let names = |ps: Vec<Project>| ps.into_iter().map(|p| p.name).collect::<Vec<_>>();

    db(&app, move |c| {
        pin(c, ORG_ID, alice, home, true).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(
        names(db(&app, move |c| pinned(c, ORG_ID, alice)).await),
        ["Hjemmearbeid"]
    );
    assert!(db(&app, move |c| pinned(c, ORG_ID, bob)).await.is_empty());

    // Order is the order pinned; pinning twice keeps one place.
    db(&app, move |c| {
        pin(c, ORG_ID, alice, kurs, true).unwrap();
        {
            pin(c, ORG_ID, alice, home, true).unwrap();
            Ok(())
        }
    })
    .await;
    assert_eq!(
        names(db(&app, move |c| pinned(c, ORG_ID, alice)).await),
        ["Hjemmearbeid", "Kurs"]
    );

    db(&app, move |c| {
        pin(c, ORG_ID, alice, home, false).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(
        names(db(&app, move |c| pinned(c, ORG_ID, alice)).await),
        ["Kurs"]
    );
    // Unpinning what is not pinned is fine.
    db(&app, move |c| {
        pin(c, ORG_ID, alice, home, false).unwrap();
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn archived_projects_leave_the_pinned_list() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "editor").await;
    let p = make(&app, "Praksis").await;
    db(&app, move |c| {
        pin(c, ORG_ID, alice, p, true).unwrap();
        {
            set_archived(c, t0(), Actor::System, ORG_ID, p, true).unwrap();
            Ok(())
        }
    })
    .await;
    assert!(db(&app, move |c| pinned(c, ORG_ID, alice)).await.is_empty());
    // Restored, it is still where it was.
    db(&app, move |c| {
        set_archived(c, t0(), Actor::System, ORG_ID, p, false).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(db(&app, move |c| pinned(c, ORG_ID, alice)).await.len(), 1);
}

#[tokio::test]
async fn pin_route_pins_for_the_signed_in_person_only() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "editor").await;
    let id = make(&app, "Hjemmearbeid").await;
    let path = format!("/projects/{id}/pin");

    let res = alice.post(&path, &[("pinned", "true")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(res.header("location"), "/settings/projects");
    assert_eq!(
        app.count("SELECT COUNT(*) FROM pinned_projects pp JOIN users u ON u.id = pp.user_id WHERE u.username = 'alice'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM pinned_projects pp JOIN users u ON u.id = pp.user_id WHERE u.username = 'bob'")
            .await,
        0
    );
    let page = alice.get("/settings/projects").await;
    assert!(page.body.contains("Unpin"), "{}", page.body);
    let page = bob.get("/settings/projects").await;
    assert!(!page.body.contains("Unpin"), "{}", page.body);

    let res = alice.post(&path, &[("pinned", "false")]).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER);
    assert_eq!(app.count("SELECT COUNT(*) FROM pinned_projects").await, 0);

    // An unknown project is a 404.
    let res = alice
        .post("/projects/9999/pin", &[("pinned", "true")])
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pin_route_only_redirects_to_this_site() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Hjemmearbeid").await;
    let path = format!("/projects/{id}/pin");
    let res = alice
        .post(&path, &[("pinned", "true"), ("next", "/")])
        .await;
    assert_eq!(res.header("location"), "/");
    for bad in [
        "https://example.com/",
        "//example.com/",
        "/\\example.com",
        "x",
        "/ø",
        "/\u{2028}evil",
        "/ /evil",
        "/a\tb",
        "/\r\nSet-Cookie: x=1",
    ] {
        let res = alice
            .post(&path, &[("pinned", "true"), ("next", bad)])
            .await;
        assert_eq!(res.header("location"), "/settings/projects", "{bad}");
    }
}

#[tokio::test]
async fn projects_are_shared_by_every_member() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "viewer").await;
    alice
        .post("/settings/projects/new", &[("name", "Hjemmearbeid")])
        .await;
    let page = bob.get("/settings/projects").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Hjemmearbeid"));
    // The tab is in the settings menu for everyone.
    assert!(page.body.contains("/settings/projects"));
    // Every member who may write adds to the same list; a viewer only
    // reads.
    let res = bob
        .post("/settings/projects/new", &[("name", "Trening")])
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.body);
    assert!(
        !page.body.contains("/settings/projects/new"),
        "{}",
        page.body
    );
    let mut carol = Web::new(&app, "carol", "editor").await;
    let res = carol
        .post("/settings/projects/new", &[("name", "Trening")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(list_len(&app, false).await, 2);
}

#[tokio::test]
async fn signed_out_visitors_are_sent_to_sign_in() {
    let app = App::new().await;
    add_user(&app, "alice", "admin").await;
    let mut anon = Web::anonymous(&app);
    for path in [
        "/settings/projects",
        "/settings/projects/new",
        "/settings/projects/1",
    ] {
        let res = anon.get(path).await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{path}");
        assert!(res.header("location").starts_with("/login"), "{path}");
    }
}

#[tokio::test]
async fn pages_render_in_both_languages() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    let id = make(&app, "Praksis").await;
    for path in [
        "/settings/projects".to_string(),
        "/settings/projects/new".to_string(),
        format!("/settings/projects/{id}"),
    ] {
        let res = alice.get(&path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
        assert!(
            res.body.contains("Praksis") || path.ends_with("new"),
            "{path}"
        );
    }
    let edit = alice.get(&format!("/settings/projects/{id}")).await;
    // Colours are a radio group with the chosen one checked.
    assert!(
        edit.body.contains(r#"value="slate" checked"#),
        "{}",
        edit.body
    );
    // Missing project: 404.
    assert_eq!(
        alice.get("/settings/projects/999").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice
            .post("/settings/projects/999", &[("name", "x")])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice
            .post("/settings/projects/999/archive", &[])
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // Norwegian once the site language is Norwegian.
    db(&app, |c| {
        vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb")
    })
    .await;
    let nb = alice.get("/settings/projects").await;
    assert_eq!(nb.status, StatusCode::OK, "{}", nb.body);
    assert!(nb.body.contains("Legg til prosjekt"), "{}", nb.body);
}

#[tokio::test]
async fn model_changes_compose_inside_a_callers_transaction() {
    let app = App::new().await;
    let id = make(&app, "Praksis").await;
    let (projects_after, audit_after) = db(&app, move |c| {
        let tx = c.transaction()?;
        insert(&tx, t0(), Actor::System, ORG_ID, &input("Kurs")).unwrap();
        update(&tx, t0(), Actor::System, ORG_ID, id, &input("Omdøpt")).unwrap();
        // A failing step undoes only itself, and the caller can still roll
        // the whole thing back.
        assert!(matches!(
            insert(&tx, t0(), Actor::System, ORG_ID, &input("")),
            Err(ProjectError::EmptyName)
        ));
        tx.rollback()?;
        Ok((
            list(c, ORG_ID, true)?.len(),
            for_subject(c, Subject::Project(id))?.len(),
        ))
    })
    .await;
    assert_eq!(projects_after, 1);
    assert_eq!(audit_after, 1);
    assert_eq!(by_name(&app, "Praksis").await.id, id);
}

#[tokio::test]
async fn a_failed_insert_leaves_no_audit_row() {
    let app = App::new().await;
    let before = app.count("SELECT COUNT(*) FROM audit_log").await;
    db(&app, |c| {
        let mut bad = input("Kurs");
        bad.color = "mauve".into();
        assert!(matches!(
            insert(c, t0(), Actor::System, ORG_ID, &bad),
            Err(ProjectError::UnknownColor)
        ));
        bad.color = "red".into();
        bad.client_id = Some(5);
        assert!(matches!(
            insert(c, t0(), Actor::System, ORG_ID, &bad),
            Err(ProjectError::UnknownClient)
        ));
        assert!(matches!(
            update(c, t0(), Actor::System, ORG_ID, 42, &input("x")),
            Err(ProjectError::NotFound)
        ));
        assert!(matches!(
            set_archived(c, t0(), Actor::System, ORG_ID, 42, true),
            Err(ProjectError::NotFound)
        ));
        assert!(matches!(
            pin(c, ORG_ID, 1, 42, true),
            Err(ProjectError::NotFound)
        ));
        Ok(())
    })
    .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM audit_log").await, before);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 0);
}

#[tokio::test]
async fn list_is_sorted_by_name_ignoring_case() {
    let app = App::new().await;
    for name in ["praksis", "Trening", "Annet", "Kurs", "Ærlig", "ørret"] {
        make(&app, name).await;
    }
    let names: Vec<String> = db(&app, |c| {
        Ok(list(c, ORG_ID, false)?
            .into_iter()
            .map(|p| p.name)
            .collect())
    })
    .await;
    assert_eq!(
        names,
        ["Annet", "Kurs", "praksis", "Trening", "Ærlig", "ørret"]
    );
}

#[tokio::test]
async fn get_finds_one_project() {
    let app = App::new().await;
    let id = make(&app, "Praksis").await;
    let found = db(&app, move |c| get(c, ORG_ID, id)).await.unwrap();
    assert_eq!(found.name, "Praksis");
    assert!(db(&app, |c| get(c, ORG_ID, 12345)).await.is_none());
    assert!(projects::COLORS.contains(&found.color.as_str()));
}

#[tokio::test]
async fn names_are_trimmed_and_unchanged_saves_are_not_logged() {
    let app = App::new().await;
    let id = db(&app, |c| {
        Ok(insert(c, t0(), Actor::System, ORG_ID, &input("  Praksis  ")).unwrap())
    })
    .await;
    assert_eq!(get_name(&app, id).await, "Praksis");
    db(&app, move |c| {
        update(c, t0(), Actor::System, ORG_ID, id, &input("Praksis")).unwrap();
        Ok(())
    })
    .await;
    let log = db(&app, move |c| for_subject(c, Subject::Project(id))).await;
    assert_eq!(log.len(), 1, "{log:?}");
}

async fn get_name(app: &App, id: i64) -> String {
    db(app, move |c| get(c, ORG_ID, id)).await.unwrap().name
}

/// A project that belongs to a second organisation.
async fn other_org_project(app: &App) -> i64 {
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO projects (id, org_id, name, color) VALUES (50, 2, 'Fremmed', 'red')"
            .into(),
    )
    .await;
    50
}

#[tokio::test]
async fn a_project_of_another_organisation_is_not_found() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "admin").await;
    let id = other_org_project(&app).await;
    let before = db(&app, move |c| get(c, 2, id)).await.unwrap();

    assert_eq!(
        alice.get(&format!("/settings/projects/{id}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice
            .post(&format!("/settings/projects/{id}"), &[("name", "Tatt")])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alice
            .post(
                &format!("/settings/projects/{id}/archive"),
                &[("archived", "true")]
            )
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    for pinned in ["true", "false"] {
        assert_eq!(
            alice
                .post(&format!("/projects/{id}/pin"), &[("pinned", pinned)])
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
    // Nothing changed, nothing was pinned or logged, and the list hides it.
    assert_eq!(db(&app, move |c| get(c, 2, id)).await.unwrap(), before);
    assert_eq!(app.count("SELECT COUNT(*) FROM pinned_projects").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM audit_log").await, 0);
    assert!(
        !alice
            .get("/settings/projects")
            .await
            .body
            .contains("Fremmed")
    );

    // The model agrees: organisation 1 does not see it, organisation 2 does.
    db(&app, move |c| {
        assert!(get(c, ORG_ID, id)?.is_none());
        assert!(matches!(
            update(c, t0(), Actor::System, ORG_ID, id, &input("x")),
            Err(ProjectError::NotFound)
        ));
        assert!(matches!(
            set_archived(c, t0(), Actor::System, ORG_ID, id, true),
            Err(ProjectError::NotFound)
        ));
        assert!(matches!(
            pin(c, ORG_ID, 1, id, false),
            Err(ProjectError::NotFound)
        ));
        assert!(list(c, ORG_ID, true)?.is_empty());
        assert_eq!(list(c, 2, true)?.len(), 1);
        update(c, t0(), Actor::System, 2, id, &input("Egen")).unwrap();
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn a_client_of_another_organisation_cannot_be_linked() {
    let app = App::new().await;
    app.exec(
        "INSERT INTO organisations (id, name) VALUES (2, 'Andre');
         INSERT INTO clients (id, org_id, name) VALUES (9, 2, 'Fremmed kunde')"
            .into(),
    )
    .await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("client_id", "9")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 0);
}

#[tokio::test]
async fn archived_clients_are_not_selectable_but_a_kept_link_stays() {
    let app = App::new().await;
    app.exec(
        "INSERT INTO clients (id, org_id, name) VALUES (7, 1, 'Kommune');
         INSERT INTO clients (id, org_id, name, archived) VALUES (8, 1, 'Gammel', 1);
         INSERT INTO projects (id, org_id, name, client_id) VALUES (60, 1, 'Praksis', 8)"
            .into(),
    )
    .await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    // Not offered for a new project, and refused when sent anyway.
    let form = alice.get("/settings/projects/new").await;
    assert!(form.body.contains("Kommune") && !form.body.contains("Gammel"));
    let res = alice
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("client_id", "8")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    // A project that already has the archived client keeps it, and the edit
    // form still shows it.
    let edit = alice.get("/settings/projects/60").await;
    assert!(edit.body.contains("Gammel"), "{}", edit.body);
    let res = alice
        .post(
            "/settings/projects/60",
            &[("name", "Praksis 2"), ("client_id", "8")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(by_name(&app, "Praksis 2").await.client_id, Some(8));
}

#[tokio::test]
async fn an_edit_keeps_what_the_form_leaves_out() {
    let app = App::new().await;
    app.exec(
        "INSERT INTO clients (id, org_id, name) VALUES (7, 1, 'Kommune');
         INSERT INTO projects (id, org_id, name, color, client_id) VALUES (60, 1, 'Praksis', 'blue', 7)"
            .into(),
    )
    .await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice
        .post("/settings/projects/60", &[("name", "Praksis 2")])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let p = by_name(&app, "Praksis 2").await;
    assert_eq!((p.color.as_str(), p.client_id), ("blue", Some(7)));
    // An empty client field is the picker's "none": it clears the client.
    alice
        .post(
            "/settings/projects/60",
            &[("name", "Praksis 2"), ("client_id", "")],
        )
        .await;
    assert_eq!(by_name(&app, "Praksis 2").await.client_id, None);
}

#[tokio::test]
async fn a_client_id_that_is_not_a_number_is_a_422_not_a_clear() {
    let app = App::new().await;
    app.exec(
        "INSERT INTO clients (id, org_id, name) VALUES (7, 1, 'Kommune');
         INSERT INTO projects (id, org_id, name, client_id) VALUES (60, 1, 'Praksis', 7)"
            .into(),
    )
    .await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    for bad in ["abc", "7x", "-3"] {
        let res = alice
            .post(
                "/settings/projects/60",
                &[("name", "Praksis"), ("client_id", bad)],
            )
            .await;
        assert_eq!(
            res.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}: {}",
            res.body
        );
        let res = alice
            .post(
                "/settings/projects/new",
                &[("name", "Kurs"), ("client_id", bad)],
            )
            .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(by_name(&app, "Praksis").await.client_id, Some(7));
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 1);
}

#[tokio::test]
async fn the_name_error_sits_on_the_name_field() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let res = alice.post("/settings/projects/new", &[("name", " ")]).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.body.contains(r#"aria-invalid="true""#), "{}", res.body);
    // The input points at the message (the kit writes a space before the id).
    assert!(
        res.body.contains("aria-describedby=\" f-name-error\""),
        "{}",
        res.body
    );
    assert!(res.body.contains(r#"id="f-name-error""#), "{}", res.body);
    // A colour error is not the name's: it stays above the form.
    let res = alice
        .post(
            "/settings/projects/new",
            &[("name", "Kurs"), ("color", "mauve")],
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!res.body.contains(r#"aria-invalid="true""#), "{}", res.body);
    assert!(res.body.contains("Pick one of the colours."));
}

#[tokio::test]
async fn a_rejected_edit_keeps_the_stored_name_as_the_title() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Praksis").await;
    let long = "y".repeat(300);
    for typed in ["", long.as_str()] {
        let res = alice
            .post(&format!("/settings/projects/{id}"), &[("name", typed)])
            .await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(res.body.contains("<title>Praksis · "), "{}", res.body);
        assert!(
            res.body.contains(r#"<h1 class="page-title">Praksis</h1>"#),
            "{}",
            res.body
        );
    }
}

#[tokio::test]
async fn writes_from_another_site_are_refused() {
    use axum::body::Body;
    use axum::http::{Request, header};
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Praksis").await;
    for path in [
        "/settings/projects/new".to_string(),
        format!("/settings/projects/{id}"),
        format!("/settings/projects/{id}/archive"),
        format!("/projects/{id}/pin"),
    ] {
        let req = Request::post(&path)
            .header(header::ORIGIN, "http://evil.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("name=Tatt&archived=true&pinned=true"))
            .unwrap();
        let res = alice.send(req).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(by_name(&app, "Praksis").await.name, "Praksis");
    assert!(!by_name(&app, "Praksis").await.archived);
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 1);
    assert_eq!(app.count("SELECT COUNT(*) FROM pinned_projects").await, 0);
}

#[tokio::test]
async fn a_name_with_markup_is_shown_escaped() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let name = r#"<script>alert(1)</script>"'&"#;
    let res = alice
        .post("/settings/projects/new", &[("name", name)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let id = by_name(&app, name).await.id;
    // The list also carries the flash message that names it.
    let list = alice.get("/settings/projects").await;
    let edit = alice.get(&format!("/settings/projects/{id}")).await;
    for page in [&list.body, &edit.body] {
        assert!(!page.contains("<script>alert(1)"), "{page}");
        assert!(
            page.contains("&lt;script&gt;alert(1)&lt;/script&gt;")
                || page.contains("&#60;script&#62;alert(1)"),
            "{page}"
        );
    }
}

#[tokio::test]
async fn the_form_sends_the_switch_off_value_before_the_switch() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let id = make(&app, "Praksis").await;
    for path in [
        "/settings/projects/new".to_string(),
        format!("/settings/projects/{id}"),
    ] {
        let body = alice.get(&path).await.body;
        let hidden = body
            .find(r#"name="counts_toward_target" value="false""#)
            .unwrap_or_else(|| panic!("no hidden false on {path}"));
        let switch = body
            .find(r#"name="counts_toward_target" value="true""#)
            .unwrap_or_else(|| panic!("no switch on {path}"));
        assert!(hidden < switch, "{path}");
    }
}
