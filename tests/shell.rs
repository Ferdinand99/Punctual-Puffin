//! The side menu (vole-kit's `Shell::Sidebar`): the entries each role sees,
//! the current entry, the number of things that need a look, and Puffin's
//! additions to the kit's files.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, Web};

/// The side menu's navigation in `body` (from `<nav class="side-nav"` to its
/// `</nav>`).
fn side_nav(body: &str) -> &str {
    let start = body
        .find(r#"<nav class="side-nav""#)
        .unwrap_or_else(|| panic!("no side menu: {body}"));
    let end = start + body[start..].find("</nav>").expect("an open side menu");
    &body[start..end]
}

/// The side-menu link to `href` (its start tag), if the menu has one.
fn side_link<'a>(nav: &'a str, href: &str) -> Option<&'a str> {
    let needle = format!(r#"<a class="side-link" href="{href}""#);
    let start = nav.find(&needle)?;
    let end = start + nav[start..].find('>')?;
    Some(&nav[start..=end])
}

/// Everybody's entries, in order.
const EVERYONE: [&str; 10] = [
    "/",
    "/entries",
    "/calendar",
    "/absences",
    "/timesheet",
    "/reports",
    "/review",
    "/settings/projects",
    "/settings/me",
    "/settings/security",
];

/// The administrators' section.
const ADMINS: [&str; 2] = ["/settings/users", "/settings/general"];

/// The organisation's pages: the menu shows them to editors (an
/// administrator of the organisation can be an editor); each page asks for
/// the organisation's administrator itself.
const ORG_PAGES: [&str; 2] = ["/settings/org", "/settings/import"];

#[tokio::test]
async fn each_role_sees_its_entries_in_order() {
    let app = App::new().await;
    for (name, role) in [("vera", "viewer"), ("mia", "editor"), ("ada", "admin")] {
        let mut web = Web::new(&app, name, role).await;
        let page = web.get("/").await;
        assert_eq!(page.status, StatusCode::OK, "{role}: {}", page.body);
        let nav = side_nav(&page.body);
        let mut last = 0;
        for href in EVERYONE {
            let at = nav
                .find(&format!(r#"<a class="side-link" href="{href}""#))
                .unwrap_or_else(|| panic!("{role}: no {href} in {nav}"));
            assert!(at > last || href == "/", "{role}: {href} out of order");
            last = at;
        }
        let admin = role == "admin";
        let editor = role != "viewer";
        for href in ADMINS {
            assert_eq!(side_link(nav, href).is_some(), admin, "{role}: {href}");
        }
        for href in ORG_PAGES {
            assert_eq!(side_link(nav, href).is_some(), editor, "{role}: {href}");
        }
        assert_eq!(nav.contains(">Manage</h2>"), editor, "{role}: {nav}");
        // The users page has the kit's name in the menu, the same as its
        // title.
        assert_eq!(nav.contains(">Users</span>"), admin, "{role}");
        // The settings item of the top bar is not an entry of its own.
        assert!(side_link(nav, "/settings").is_none(), "{role}");
        // The account at the foot, with the role.
        assert!(page.body.contains(r#"class="side-account""#), "{role}");
    }
}

#[tokio::test]
async fn the_current_page_is_marked() {
    let app = App::new().await;
    let mut ada = Web::new(&app, "ada", "admin").await;
    for (path, current) in [
        ("/", "/"),
        ("/entries", "/entries"),
        ("/absences", "/absences"),
        ("/timesheet", "/timesheet"),
        ("/reports", "/reports"),
        ("/review", "/review"),
        ("/settings/projects", "/settings/projects"),
        ("/settings/me", "/settings/me"),
        ("/settings/org", "/settings/org"),
        ("/settings/users", "/settings/users"),
        ("/settings/general", "/settings/general"),
        ("/settings/security", "/settings/security"),
    ] {
        let page = ada.get(path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        let nav = side_nav(&page.body);
        for href in EVERYONE.iter().chain(ADMINS.iter()).chain(ORG_PAGES.iter()) {
            let link = side_link(nav, href).unwrap();
            assert_eq!(
                link.contains(r#"aria-current="page""#),
                *href == current,
                "{path}: {link}"
            );
        }
    }
}

#[tokio::test]
async fn the_frame_has_landmarks_and_a_fold_button() {
    let app = App::new().await;
    let mut mia = Web::new(&app, "mia", "editor").await;
    let page = mia.get("/").await;
    let body = &page.body;
    assert!(body.contains(r#"<body class="has-side">"#), "{body}");
    assert!(body.contains(r##"<a class="skip" href="#main">"##));
    assert!(body.contains(r#"<main id="main""#));
    // Folding on a wide screen and the drawer on a phone are buttons that say
    // what they control.
    assert!(body.contains(r#"data-side-collapse aria-controls="side" aria-expanded="true""#));
    assert!(body.contains(r#"data-side-open aria-controls="side" aria-expanded="false""#));
    // The kit's side-menu files, with Puffin's parts.
    assert!(body.contains(r#"<link rel="stylesheet" href="/static/shell.css">"#));
    assert!(body.contains(r#"<script src="/static/shell.js"></script>"#));
    // The page's title has the picture of its entry.
    assert!(
        body.contains(r#"<h1 class="page-title page-title-icon">"#),
        "{body}"
    );
}

#[tokio::test]
async fn the_menu_speaks_norwegian() {
    let app = App::new().await;
    let mut ada = Web::new(&app, "ada", "admin").await;
    app.puffin
        .core
        .with_conn(|c| vole_kit::db::settings::set(c, vole_kit::db::settings::LANGUAGE, "nb"))
        .await
        .unwrap();
    let page = ada.get("/").await;
    let nav = side_nav(&page.body);
    for label in [
        "I dag",
        "Oppføringer",
        "Kalender",
        "Fravær",
        "Timeliste",
        "Rapporter",
        "Må sjekkes",
        "Prosjekter",
        "Meg",
        "Brukere",
        "Organisasjon",
    ] {
        assert!(nav.contains(&format!(">{label}</span>")), "{label}: {nav}");
    }
    assert!(nav.contains(">Administrer</h2>"), "{nav}");
}

/// Adds an entry for the signed-in person and marks it for a look.
async fn flagged_entry(web: &mut Web<'_>, day: &str) {
    let res = web
        .post(
            "/entries/new",
            &[("date", day), ("start", "08:00"), ("end", "16:00")],
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    web.app
        .exec(
            "UPDATE time_entries SET status = 'needs_review', review_reason = 'auto_closed'
              WHERE id = (SELECT MAX(id) FROM time_entries)"
                .to_string(),
        )
        .await;
}

#[tokio::test]
async fn the_review_count_is_the_persons_own() {
    let app = App::new().await;
    let mut alice = Web::new(&app, "alice", "editor").await;
    let mut bob = Web::new(&app, "bob", "admin").await;
    let mut vera = Web::new(&app, "vera", "viewer").await;

    let none = alice.get("/review/count").await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.body);
    assert_eq!(none.json()["count"], 0);
    assert!(none.header("content-type").starts_with("application/json"));
    assert_eq!(none.header("cache-control"), "no-store");

    flagged_entry(&mut alice, "2026-12-07").await;
    flagged_entry(&mut alice, "2026-12-08").await;
    assert_eq!(alice.get("/review/count").await.json()["count"], 2);
    // The same number as the page.
    let page = alice.get("/review").await;
    assert!(page.body.contains("2 to check"), "{}", page.body);
    // Somebody else's list is not counted, an administrator's included.
    assert_eq!(bob.get("/review/count").await.json()["count"], 0);
    assert_eq!(vera.get("/review/count").await.json()["count"], 0);

    // Approved, it is gone.
    let id = app
        .count("SELECT MAX(id) FROM time_entries")
        .await
        .to_string();
    let res = alice
        .post("/review/approve", &[("kind", "entry"), ("id", &id)])
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert_eq!(alice.get("/review/count").await.json()["count"], 1);

    // Not signed in: no number.
    let anon = Web::anonymous(&app).get("/review/count").await;
    assert_ne!(anon.status, StatusCode::OK);
}

/// `GET path` without cookies; the body as text.
async fn asset(app: &App, path: &str, etag: Option<&str>) -> (StatusCode, String, String) {
    let mut req = Request::get(path);
    if let Some(tag) = etag {
        req = req.header(header::IF_NONE_MATCH, tag);
    }
    let res = app.send(req.body(Body::empty()).unwrap()).await;
    let tag = res.header("etag").to_string();
    (res.status, res.body, tag)
}

#[tokio::test]
async fn the_kits_files_carry_puffins_parts() {
    let app = App::new().await;
    for (path, kit_part, own_part) in [
        (
            "/static/style.css",
            "Vigilant Vole design system",
            "--brand: light-dark(#c4301b",
        ),
        (
            "/static/shell.css",
            "vole-kit side-menu shell",
            ".side-count",
        ),
        (
            "/static/shell.js",
            "vole-kit side-menu shell",
            "/review/count",
        ),
    ] {
        let (status, body, tag) = asset(&app, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let kit_at = body.find(kit_part).unwrap_or_else(|| panic!("{path}: kit"));
        let own_at = body.find(own_part).unwrap_or_else(|| panic!("{path}: own"));
        assert!(
            kit_at < own_at,
            "{path}: Puffin's part comes after the kit's"
        );
        assert!(!tag.is_empty(), "{path}");
        let (again, _, _) = asset(&app, path, Some(&tag)).await;
        assert_eq!(again, StatusCode::NOT_MODIFIED, "{path}");
    }
    // The brand colour is also in the side menu's sheet, which sets its own
    // tint for the current entry after style.css.
    let (_, shell, _) = asset(&app, "/static/shell.css", None).await;
    let kit_tint = shell.find("--brand-text: light-dark(#6656e8").unwrap();
    let own_tint = shell.find("--brand-text: light-dark(#ad2914").unwrap();
    assert!(kit_tint < own_tint);
}

#[tokio::test]
async fn the_shell_script_builds_the_org_picker_the_banner_and_the_manage_filter() {
    let app = App::new().await;
    let (status, js, _) = asset(&app, "/static/shell.js", None).await;
    assert_eq!(status, StatusCode::OK);
    // The picker posts to the switch, the banner and the filter read the
    // answer of /org/current.
    assert!(js.contains("/org/current"), "{js}");
    assert!(js.contains("/org/switch"), "{js}");
    assert!(js.contains("org_admin"), "{js}");
    // The entries hidden from whoever does not administer the organisation.
    assert!(js.contains("/settings/org"), "{js}");
    assert!(js.contains("/settings/import"), "{js}");
}
