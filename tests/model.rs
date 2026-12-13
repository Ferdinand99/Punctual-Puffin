//! The schema's constraints, the organisation and member helpers, the audit
//! log and the stored time form.

mod common;

use common::{App, add_org, add_user, put_in_org};
use punctual_puffin::absences::{self, AbsenceError, AbsenceInput};
use punctual_puffin::audit::{Actor, Subject, for_subject, record_at};
use punctual_puffin::db::{ReviewReason, Source, Status, parse_ts, ts};
use punctual_puffin::entries::{self, EntryError, EntryInput};
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::me;
use punctual_puffin::org::{self, DEFAULT_ORG_ID as ORG_ID};
use punctual_puffin::privacy;
use punctual_puffin::summary::AbsenceKind;
use punctual_puffin::zones::{self, ZoneError, ZoneInput};
use rusqlite::{Connection, params};
use serde_json::json;
use vole_kit::db::settings;

fn t0() -> jiff::Timestamp {
    "2026-03-29T10:00:00Z".parse().unwrap()
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

/// Whether the database rejects the statement.
async fn rejected(app: &App, sql: String) -> bool {
    db(app, move |c| Ok(c.execute(&sql, []).is_err())).await
}

fn entry_sql(user: i64, end: &str, source: &str) -> String {
    format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {user}, '2026-03-29T08:00:00Z', {end}, '{source}')"
    )
}

#[tokio::test]
async fn one_running_entry_per_person() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob", "editor").await;
    app.exec(entry_sql(alice, "NULL", "timer")).await;
    assert!(rejected(&app, entry_sql(alice, "NULL", "timer")).await);
    // Another person may run a timer at the same time, and a finished entry
    // is no obstacle.
    app.exec(entry_sql(bob, "NULL", "timer")).await;
    app.exec(entry_sql(alice, "'2026-03-29T09:00:00Z'", "manual"))
        .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 3);
}

#[tokio::test]
async fn end_must_be_after_start() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    assert!(rejected(&app, entry_sql(alice, "'2026-03-29T08:00:00Z'", "manual")).await);
}

async fn entry_with_id(app: &App) -> i64 {
    let alice = add_user(app, "alice", "admin").await;
    app.exec(entry_sql(alice, "'2026-03-29T16:00:00Z'", "manual"))
        .await;
    app.count("SELECT id FROM time_entries").await
}

#[tokio::test]
async fn breaks_need_minutes_or_range() {
    let app = App::new().await;
    let e = entry_with_id(&app).await;
    let ins = |cols: &'static str, vals: &'static str| {
        rejected(
            &app,
            format!("INSERT INTO breaks (entry_id, {cols}) VALUES ({e}, {vals})"),
        )
    };
    assert!(!ins("minutes", "30").await);
    assert!(
        !ins(
            "start_at, end_at",
            "'2026-03-29T11:00:00Z', '2026-03-29T11:15:00Z'"
        )
        .await
    );
    // Both forms at once, neither, zero minutes, a range that ends before it
    // starts, a range with minutes only on one side.
    assert!(ins("minutes, start_at", "30, '2026-03-29T11:00:00Z'").await);
    assert!(ins("minutes", "NULL").await);
    assert!(ins("minutes", "0").await);
    assert!(ins("minutes", "-5").await);
    assert!(
        ins(
            "start_at, end_at",
            "'2026-03-29T11:15:00Z', '2026-03-29T11:00:00Z'"
        )
        .await
    );
    assert!(ins("end_at", "'2026-03-29T11:15:00Z'").await);
}

#[tokio::test]
async fn one_open_break_per_entry() {
    let app = App::new().await;
    let e = entry_with_id(&app).await;
    let open =
        format!("INSERT INTO breaks (entry_id, start_at) VALUES ({e}, '2026-03-29T11:00:00Z')");
    app.exec(open.clone()).await;
    assert!(rejected(&app, open).await);
    // A closed break next to the open one is fine.
    app.exec(format!(
        "INSERT INTO breaks (entry_id, start_at, end_at)
         VALUES ({e}, '2026-03-29T09:00:00Z', '2026-03-29T09:10:00Z')"
    ))
    .await;
}

#[tokio::test]
async fn status_and_reason_go_together() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let ins = |status: &str, reason: &str| {
        rejected(
            &app,
            format!(
                "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, status, review_reason)
                 VALUES (1, {alice}, '2026-03-29T08:00:00Z', '2026-03-29T09:00:00Z', 'zone', '{status}', {reason})"
            ),
        )
    };
    assert!(ins("needs_review", "NULL").await);
    assert!(ins("ok", "'auto_closed'").await);
    assert!(ins("needs_review", "'because'").await);
    assert!(ins("maybe", "NULL").await);
    assert!(!ins("needs_review", "'auto_closed'").await);
    assert!(!ins("ok", "NULL").await);
}

#[tokio::test]
async fn source_values_are_checked() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bad = format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
         VALUES (1, {alice}, '2026-03-29T08:00:00Z', '2026-03-29T09:00:00Z', 'calendar')"
    );
    assert!(rejected(&app, bad).await);
    assert_eq!(Source::ALL.len(), 5);
    for (i, source) in Source::ALL.iter().enumerate() {
        let day = i + 1;
        let ok = format!(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
             VALUES (1, {alice}, '2026-03-0{day}T08:00:00Z', '2026-03-0{day}T09:00:00Z', '{}')",
            source.as_str()
        );
        app.exec(ok).await;
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 5);
}

#[test]
fn enums_roundtrip_the_schema_strings() {
    for s in Source::ALL {
        assert_eq!(Source::parse(s.as_str()), Some(*s));
    }
    for s in Status::ALL {
        assert_eq!(Status::parse(s.as_str()), Some(*s));
    }
    for r in ReviewReason::ALL {
        assert_eq!(ReviewReason::parse(r.as_str()), Some(*r));
    }
    assert_eq!(Status::NeedsReview.as_str(), "needs_review");
    assert_eq!(ReviewReason::StoppedByOther.as_str(), "stopped_by_other");
    assert_eq!(
        ReviewReason::PossibleDuplicate.as_str(),
        "possible_duplicate"
    );
    assert_eq!(Source::parse("calendar"), None);
    assert_eq!(Source::parse("Manual"), None);
    assert_eq!(ReviewReason::parse(""), None);
}

#[tokio::test]
async fn enum_strings_are_accepted_by_the_schema() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    for (i, reason) in ReviewReason::ALL.iter().enumerate() {
        let sql = format!(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, status, review_reason)
             VALUES (1, {alice}, '2026-03-0{d}T08:00:00Z', '2026-03-0{d}T09:00:00Z', 'zone', '{s}', '{r}')",
            d = i + 1,
            s = Status::NeedsReview.as_str(),
            r = reason.as_str()
        );
        app.exec(sql).await;
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 6);
}

#[tokio::test]
async fn zone_event_dedupe() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    app.exec(format!(
        "INSERT INTO zones (org_id, user_id, public_id, name) VALUES (1, {alice}, 'pz_aaaaaaaaaaaaaaaa', 'Site')"
    ))
    .await;
    let ev = |kind: &str, at: &str, event_id: &str, outcome: &str| {
        let sql = format!(
            "INSERT INTO zone_events (zone_id, user_id, kind, occurred_at, received_at, event_id, outcome)
             VALUES (1, {alice}, '{kind}', '{at}', '{at}', {event_id}, '{outcome}')"
        );
        sql
    };
    let rej = |sql: String| rejected(&app, sql);
    app.exec(ev("enter", "2026-03-29T08:00:00Z", "'e1'", "recorded"))
        .await;
    // The same event id again, at another time.
    assert!(rej(ev("enter", "2026-03-29T08:05:00Z", "'e1'", "recorded")).await);
    // The same kind at the same time, without an id.
    assert!(rej(ev("enter", "2026-03-29T08:00:00Z", "NULL", "recorded")).await);
    // The same event reported twice is logged as duplicates, any number of times.
    assert!(!rej(ev("enter", "2026-03-29T08:00:00Z", "'e1'", "duplicate")).await);
    assert!(!rej(ev("enter", "2026-03-29T08:00:00Z", "'e1'", "duplicate")).await);
    // A leave at the same instant is another event.
    assert!(!rej(ev("leave", "2026-03-29T08:00:00Z", "'e2'", "recorded")).await);
    assert!(rej(ev("leave", "2026-03-29T09:00:00Z", "'e3'", "maybe")).await);
}

#[tokio::test]
async fn external_id_is_unique_per_source() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let ins = |end: &str, id: &str| {
        format!(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, external_source, external_id)
             VALUES (1, {alice}, '2026-03-29T08:00:00Z', '{end}', 'import', 'solidtime', '{id}')"
        )
    };
    app.exec(ins("2026-03-29T09:00:00Z", "u1")).await;
    assert!(rejected(&app, ins("2026-03-29T10:00:00Z", "u1")).await);
    app.exec(ins("2026-03-29T10:00:00Z", "u2")).await;
}

#[tokio::test]
async fn deleting_user_cascades() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob", "editor").await;
    for u in [alice, bob] {
        db(&app, move |c| org::ensure_member(c, u).map(|_| ())).await;
        app.exec(format!(
            "INSERT INTO projects (org_id, name, created_by) VALUES (1, 'P{u}', {u});
             INSERT INTO time_entries (org_id, user_id, project_id, start_at, end_at, source)
               VALUES (1, {u}, last_insert_rowid(), '2026-03-29T08:00:00Z', '2026-03-29T09:00:00Z', 'manual');
             INSERT INTO breaks (entry_id, minutes) VALUES (last_insert_rowid(), 15);
             INSERT INTO tags (org_id, name) VALUES (1, 'T{u}');
             INSERT INTO entry_tags (entry_id, tag_id)
               VALUES ((SELECT id FROM time_entries WHERE user_id = {u}), last_insert_rowid());
             INSERT INTO imports (org_id, kind, started_by, started_at, file_sha256, status)
               VALUES (1, 'solidtime', {u}, '2026-03-29T09:00:00Z', 'abc', 'done');
             INSERT INTO exports (org_id, subject_user_id, requested_by, kind, format, period_from, period_to, needs_review_count, at)
               VALUES (1, {u}, {u}, 'timesheet', 'csv', '2026-03-01', '2026-03-31', 0, '2026-03-29T09:00:00Z');
             INSERT INTO absences (org_id, user_id, day, kind, minutes) VALUES (1, {u}, '2026-03-30', 'holiday', 450);
             INSERT INTO zones (org_id, user_id, public_id, name) VALUES (1, {u}, 'pz_{u}', 'Z');
             INSERT INTO tags (org_id, name) VALUES (1, 'Z{u}');
             INSERT INTO zone_tags (zone_id, tag_id)
               VALUES ((SELECT id FROM zones WHERE user_id = {u}), last_insert_rowid());
             INSERT INTO zone_events (zone_id, user_id, kind, occurred_at, received_at, outcome)
               VALUES ((SELECT id FROM zones WHERE user_id = {u}), {u}, 'enter', '2026-03-29T08:00:00Z', '2026-03-29T08:00:01Z', 'recorded');
             INSERT INTO hook_keys (user_id, kind, key_hash, key_prefix) VALUES ({u}, 'zone', 'h{u}', 'pfh_');
             INSERT INTO workouts (user_id, origin, dedupe_key, start_at, duration_s, activity_type, first_seen_at, last_seen_at)
               VALUES ({u}, 'garmin', 'x:garmin:1', '2026-03-29T07:00:00Z', 1800, 'running', '2026-03-29T09:00:00Z', '2026-03-29T09:00:00Z');
             INSERT INTO pinned_projects (user_id, project_id) VALUES ({u}, (SELECT MAX(id) FROM projects));
             INSERT INTO audit_log (org_id, at, subject_user_id, subject_kind, subject_id, action)
               VALUES (1, '2026-03-29T09:00:00Z', {u}, 'entry', 1, 'create');"
        ))
        .await;
    }
    db(&app, move |c| {
        c.execute("DELETE FROM users WHERE id = ?1", params![alice])
            .map(|_| ())
    })
    .await;
    for table in [
        "time_entries",
        "breaks",
        "absences",
        "zones",
        "hook_keys",
        "workouts",
        "members",
        "pinned_projects",
        "audit_log",
        "entry_tags",
        "zone_events",
        "zone_tags",
        "exports",
    ] {
        let sql: &'static str = Box::leak(format!("SELECT COUNT(*) FROM {table}").into_boxed_str());
        assert_eq!(app.count(sql).await, 1, "{table}: only bob's row is left");
    }
    // The project and the import are shared; the person who made them is gone.
    assert_eq!(app.count("SELECT COUNT(*) FROM projects").await, 2);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM projects WHERE created_by IS NULL")
            .await,
        1
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM imports").await, 2);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM imports WHERE started_by IS NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn deleting_a_project_keeps_entries_but_clears_references() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    db(&app, move |c| org::ensure_member(c, alice).map(|_| ())).await;
    app.exec(format!(
        "INSERT INTO projects (org_id, name) VALUES (1, 'Praksis');
         UPDATE members SET workout_project_id = last_insert_rowid() WHERE user_id = {alice};
         INSERT INTO time_entries (org_id, user_id, project_id, start_at, end_at, source)
           VALUES (1, {alice}, last_insert_rowid(), '2026-03-29T08:00:00Z', '2026-03-29T09:00:00Z', 'manual');
         DELETE FROM projects;"
    ))
    .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE project_id IS NULL")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM members WHERE workout_project_id IS NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn ensure_member_creates_once() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let (a, b, found) = db(&app, move |c| {
        Ok((
            org::ensure_member(c, alice)?,
            org::ensure_member(c, alice)?,
            org::member(c, alice)?,
        ))
    })
    .await;
    assert_eq!(a, b);
    assert_eq!(found, Some(a.clone()));
    assert_eq!(a.user_id, alice);
    assert_eq!(a.org_id, ORG_ID);
    assert_eq!(a.display_name, "alice");
    assert!(a.is_admin);
    assert_eq!(a.workout_project_id, None);
    assert_eq!(app.count("SELECT COUNT(*) FROM members").await, 1);
}

#[tokio::test]
async fn member_needs_an_existing_user() {
    let app = App::new().await;
    assert!(db(&app, |c| Ok(org::ensure_member(c, 999).is_err())).await);
    assert_eq!(db(&app, |c| org::member(c, 999)).await, None);
}

#[tokio::test]
async fn member_settings_and_listing() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob", "editor").await;
    let carol = add_user(&app, "carol", "editor").await;
    // Name order differs from id order: dave sorts first, and "Bob B" (by its
    // display name) sorts after alice.
    let dave = add_user(&app, "dave", "editor").await;
    app.exec(format!(
        "UPDATE users SET display_name = 'Bob B' WHERE id = {bob};
         UPDATE users SET display_name = 'aaron' WHERE id = {dave};"
    ))
    .await;
    app.exec("INSERT INTO projects (org_id, name) VALUES (1, 'Trening')".to_string())
        .await;
    let (all, bob_row) = db(&app, move |c| {
        for u in [alice, bob, carol, dave] {
            org::ensure_member(c, u)?;
        }
        org::set_weekly_target(c, bob, jiff::civil::date(2026, 1, 5), Some(2250))?;
        org::set_workout_project(c, bob, Some(1))?;
        org::set_vacation_days(c, bob, 2026, Some(27))?;
        // Not active: left out of the list, but still found by id.
        c.execute("UPDATE users SET active = 0 WHERE id = ?1", params![carol])?;
        Ok((org::members(c, ORG_ID)?, org::member(c, bob)?.unwrap()))
    })
    .await;
    assert_eq!(
        all.iter().map(|m| m.user_id).collect::<Vec<_>>(),
        [dave, alice, bob]
    );
    assert_eq!(bob_row.display_name, "Bob B");
    assert!(!bob_row.is_admin);
    assert_eq!(bob_row.workout_project_id, Some(1));
    assert_eq!(
        db(&app, move |c| org::member(c, carol))
            .await
            .map(|m| m.user_id),
        Some(carol)
    );
    // The target holds from its Monday; the vacation days are per year.
    // Both are checked, and can be removed.
    db(&app, move |c| {
        use jiff::civil::date;
        let plan = org::target_plan(c, bob)?;
        assert_eq!(plan.at(date(2026, 1, 4)), None);
        assert_eq!(plan.at(date(2026, 1, 5)), Some(2250));
        assert_eq!(org::vacation_days(c, bob, 2026)?, 27);
        assert_eq!(
            org::vacation_days(c, bob, 2027)?,
            org::DEFAULT_VACATION_DAYS
        );
        let monday = date(2026, 6, 1);
        assert!(org::set_weekly_target(c, bob, monday, Some(7205)).is_err());
        assert!(org::set_weekly_target(c, bob, monday, Some(-5)).is_err());
        assert!(org::set_weekly_target(c, bob, monday, Some(2251)).is_err());
        // Not a Monday.
        assert!(org::set_weekly_target(c, bob, date(2026, 6, 2), Some(2250)).is_err());
        assert!(org::set_vacation_days(c, bob, 2026, Some(367)).is_err());
        org::set_weekly_target(c, bob, monday, None)?;
        let plan = org::target_plan(c, bob)?;
        assert_eq!(plan.at(date(2026, 5, 31)), Some(2250));
        assert_eq!(plan.at(date(2026, 6, 1)), None);
        // 0 is stored as no target; the same Monday is replaced.
        org::set_weekly_target(c, bob, monday, Some(0))?;
        org::set_weekly_target(c, bob, monday, Some(1800))?;
        assert_eq!(org::target_plan(c, bob)?.at(date(2026, 6, 1)), Some(1800));
        org::set_vacation_days(c, bob, 2026, None)?;
        assert_eq!(org::vacation_days(c, bob, 2026)?, 25);
        Ok(())
    })
    .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 2);
}

#[tokio::test]
async fn org_defaults() {
    let app = App::new().await;
    let o = db(&app, |c| org::org(c, ORG_ID)).await;
    assert_eq!(o.id, 1);
    assert_eq!(o.timezone, "Europe/Oslo");
    assert!(o.admin_sees_all);
    assert_eq!(o.max_timer_hours, 12);
}

#[tokio::test]
async fn update_org_syncs_kit_timezone() {
    let app = App::new().await;
    let (o, tz) = db(&app, |c| {
        let mut o = org::org(c, ORG_ID)?;
        o.timezone = "Europe/Berlin".into();
        o.name = "Berlin office".into();
        o.admin_sees_all = false;
        o.max_timer_hours = 10;
        org::update_org(c, &o)?;
        Ok((org::org(c, ORG_ID)?, settings::get(c, settings::TIMEZONE)?))
    })
    .await;
    assert_eq!(tz.as_deref(), Some("Europe/Berlin"));
    assert_eq!(o.timezone, "Europe/Berlin");
    assert_eq!(o.name, "Berlin office");
    assert!(!o.admin_sees_all);
    assert_eq!(o.max_timer_hours, 10);
}

#[tokio::test]
async fn org_limits_are_checked() {
    let app = App::new().await;
    assert!(rejected(&app, "UPDATE organisations SET max_timer_hours = 0".into()).await);
    assert!(rejected(&app, "UPDATE organisations SET max_timer_hours = 25".into()).await);
}

#[tokio::test]
async fn audit_records_actor_and_diff() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob", "editor").await;
    let rows = db(&app, move |c| {
        let before = json!({"end": "2026-03-29T09:00:00Z"});
        let after = json!({"end": "2026-03-29T10:00:00Z"});
        record_at(
            c,
            1,
            t0(),
            Actor::User(alice),
            Some(bob),
            Subject::Entry(5),
            "update",
            Some(&before),
            Some(&after),
        )?;
        record_at(
            c,
            1,
            t0(),
            Actor::System,
            Some(bob),
            Subject::Entry(5),
            "auto_close",
            None,
            None,
        )?;
        record_at(
            c,
            1,
            t0(),
            Actor::User(alice),
            None,
            Subject::Project(5),
            "create",
            None,
            None,
        )?;
        for_subject(c, Subject::Entry(5))
    })
    .await;
    assert_eq!(rows.len(), 2, "only the log of entry 5");
    let first = &rows[0];
    assert_eq!(first.actor_user_id, Some(alice));
    assert_eq!(first.subject_user_id, Some(bob));
    assert_eq!(first.subject_kind, "entry");
    assert_eq!(first.subject_id, 5);
    assert_eq!(first.action, "update");
    assert_eq!(first.before, Some(json!({"end": "2026-03-29T09:00:00Z"})));
    assert_eq!(first.after, Some(json!({"end": "2026-03-29T10:00:00Z"})));
    assert_eq!(rows[1].actor_user_id, None, "the system");
    assert_eq!(rows[1].before, None);
    assert_eq!(rows[1].after, None);
    assert!(rows[0].id < rows[1].id);
}

#[tokio::test]
async fn audit_uses_the_given_time_and_org_subject() {
    let app = App::new().await;
    let at: jiff::Timestamp = "2026-12-11T10:00:00Z".parse().unwrap();
    let rows = db(&app, move |c| {
        record_at(
            c,
            1,
            at,
            Actor::System,
            None,
            Subject::Org(1),
            "update",
            None,
            None,
        )?;
        for_subject(c, Subject::Org(1))
    })
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].at, at);
    assert_eq!(rows[0].subject_kind, "org");
    assert_eq!(rows[0].subject_id, ORG_ID);
}

#[tokio::test]
async fn audit_actor_is_cleared_when_the_user_is_deleted() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    db(&app, move |c| {
        record_at(
            c,
            1,
            t0(),
            Actor::User(alice),
            None,
            Subject::Tag(1),
            "create",
            None,
            None,
        )?;
        c.execute("DELETE FROM users WHERE id = ?1", params![alice])?;
        let rows = for_subject(c, Subject::Tag(1))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].actor_user_id, None);
        Ok(())
    })
    .await;
}

#[test]
fn ts_roundtrip() {
    let t = parse_ts("2026-03-29T01:30:00Z").unwrap();
    assert_eq!(ts(t), "2026-03-29T01:30:00Z");
    assert_eq!(t.as_second(), 1_774_747_800);
    for bad in [
        "2026-03-29 01:30:00",
        "2026-03-29T01:30:00",
        "2026-03-29T01:30:00+01:00",
        "2026-03-29T01:30:00.5Z",
        "2026-3-29T01:30:00Z",
        "2026-03-29",
        "",
    ] {
        assert!(parse_ts(bad).is_err(), "{bad:?} must not parse");
    }
}

#[test]
fn ts_drops_fractions_of_a_second() {
    let t: jiff::Timestamp = "2026-12-31T23:59:59.987654321Z".parse().unwrap();
    assert_eq!(ts(t), "2026-12-31T23:59:59Z");
    let before_epoch = jiff::Timestamp::from_millisecond(-1500).unwrap();
    assert_eq!(ts(before_epoch), "1969-12-31T23:59:58Z");
}

#[tokio::test]
async fn update_org_works_inside_a_transaction_with_an_audit_row() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    db(&app, move |c| {
        let tx = c.transaction()?;
        let mut o = org::org(&tx, ORG_ID)?;
        let before = json!({"timezone": o.timezone});
        o.timezone = "Europe/Berlin".into();
        org::update_org(&tx, &o)?;
        record_at(
            &tx,
            1,
            t0(),
            Actor::User(alice),
            None,
            Subject::Org(1),
            "update",
            Some(&before),
            Some(&json!({"timezone": o.timezone})),
        )?;
        tx.commit()?;
        assert_eq!(org::org(c, ORG_ID)?.timezone, "Europe/Berlin");
        assert_eq!(for_subject(c, Subject::Org(1))?.len(), 1);
        assert_eq!(
            settings::get(c, settings::TIMEZONE)?.as_deref(),
            Some("Europe/Berlin")
        );
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn update_org_rolled_back_with_the_caller_leaves_nothing() {
    let app = App::new().await;
    db(&app, |c| {
        let kit_before = settings::get(c, settings::TIMEZONE)?;
        let tx = c.transaction()?;
        let mut o = org::org(&tx, ORG_ID)?;
        o.timezone = "Europe/Berlin".into();
        org::update_org(&tx, &o)?;
        tx.rollback()?;
        assert_eq!(org::org(c, ORG_ID)?.timezone, "Europe/Oslo");
        assert_eq!(settings::get(c, settings::TIMEZONE)?, kit_before);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn update_org_failures_change_nothing() {
    let app = App::new().await;
    db(&app, |c| {
        let mut o = org::org(c, ORG_ID)?;
        let kit_before = settings::get(c, settings::TIMEZONE)?;
        // No such organisation: an error, and the kit setting is not written.
        let mut missing = o.clone();
        missing.id = 99;
        missing.timezone = "Europe/Berlin".into();
        assert!(matches!(
            org::update_org(c, &missing),
            Err(rusqlite::Error::QueryReturnedNoRows)
        ));
        assert_eq!(settings::get(c, settings::TIMEZONE)?, kit_before);
        // A value the schema rejects: nothing written, and the connection is
        // left outside any savepoint.
        o.max_timer_hours = 99;
        o.timezone = "Europe/Berlin".into();
        assert!(org::update_org(c, &o).is_err());
        assert_eq!(org::org(c, ORG_ID)?.timezone, "Europe/Oslo");
        assert_eq!(settings::get(c, settings::TIMEZONE)?, kit_before);
        assert!(c.is_autocommit());
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn deleting_an_entry_dismisses_its_workout() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
           VALUES (1, {alice}, '2026-03-29T07:00:00Z', '2026-03-29T07:30:00Z', 'workout');
         INSERT INTO workouts (user_id, origin, dedupe_key, external_id, start_at, duration_s,
                               activity_type, entry_id, first_seen_at, last_seen_at)
           VALUES ({alice}, 'garmin', 'x:garmin:1000000001', '1000000001', '2026-03-29T07:00:00Z', 1800,
                   'running', last_insert_rowid(), '2026-03-29T08:00:00Z', '2026-03-29T08:00:00Z');
         INSERT INTO time_entries (org_id, user_id, start_at, end_at, source)
           VALUES (1, {alice}, '2026-03-30T07:00:00Z', '2026-03-30T07:30:00Z', 'workout');
         INSERT INTO workouts (user_id, origin, dedupe_key, external_id, start_at, duration_s,
                               activity_type, entry_id, first_seen_at, last_seen_at)
           VALUES ({alice}, 'garmin', 'x:garmin:1000000002', '1000000002', '2026-03-30T07:00:00Z', 1800,
                   'running', last_insert_rowid(), '2026-03-30T08:00:00Z', '2026-03-30T08:00:00Z');
         DELETE FROM time_entries WHERE start_at LIKE '2026-03-29%';"
    ))
    .await;
    // The deleted entry's workout stays, cut loose and dismissed, so a later
    // resend of the same Garmin id is not made into an entry again.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM workouts
              WHERE dedupe_key = 'x:garmin:1000000001' AND dismissed = 1 AND entry_id IS NULL"
        )
        .await,
        1
    );
    // The other workout keeps its entry.
    assert_eq!(
        app.count(
            "SELECT COUNT(*) FROM workouts
              WHERE dedupe_key = 'x:garmin:1000000002' AND dismissed = 0 AND entry_id IS NOT NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_second_start_on_the_same_data_applies_no_migrations() {
    let app = App::new().await;
    let names = |app: &App| {
        let core = app.puffin.core.clone();
        async move {
            core.with_conn(|c| {
                let mut stmt = c.prepare("SELECT name FROM schema_migrations ORDER BY rowid")?;
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap()
        }
    };
    let first = names(&app).await;
    assert!(first.iter().any(|n| n == "0001_puffin.sql"));
    let again = punctual_puffin::start(&app.dir, None).await.unwrap();
    assert_eq!(
        again
            .core
            .with_conn(
                |c| c.query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r
                    .get::<_, i64>(0))
            )
            .await
            .unwrap(),
        first.len() as i64
    );
    assert_eq!(names(&app).await, first);
}

#[test]
fn parse_ts_errors_name_the_column() {
    let err = punctual_puffin::db::parse_ts_at("nope", 4).unwrap_err();
    assert!(matches!(
        err,
        rusqlite::Error::FromSqlConversionFailure(4, _, _)
    ));
}

#[tokio::test]
async fn org_reads_the_row_it_is_given() {
    let app = App::new().await;
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Andre')".into())
        .await;
    let (first, second, missing) = db(&app, |c| {
        Ok((org::org(c, 1)?, org::org(c, 2)?, org::get(c, 99)?))
    })
    .await;
    assert_eq!(first.name, "Punctual Puffin");
    assert_eq!(second.id, 2);
    assert_eq!(second.name, "Andre");
    assert!(missing.is_none());
    assert!(
        db(&app, |c| Ok(matches!(
            org::org(c, 99),
            Err(rusqlite::Error::QueryReturnedNoRows)
        )))
        .await
    );
}

#[tokio::test]
async fn all_lists_the_organisations_by_id() {
    let app = App::new().await;
    app.exec("INSERT INTO organisations (id, name) VALUES (3, 'Tredje')".into())
        .await;
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Andre')".into())
        .await;
    let names: Vec<(i64, String)> = db(&app, |c| {
        Ok(org::all(c)?.into_iter().map(|o| (o.id, o.name)).collect())
    })
    .await;
    assert_eq!(
        names,
        vec![
            (1, "Punctual Puffin".to_string()),
            (2, "Andre".to_string()),
            (3, "Tredje".to_string())
        ]
    );
}

#[tokio::test]
async fn create_copies_the_settings_of_the_model() {
    use punctual_puffin::period::HolidayCalendar;
    let app = App::new().await;
    let like = org::Org {
        id: 1,
        name: "Model".into(),
        timezone: "Europe/Oslo".into(),
        admin_sees_all: false,
        max_timer_hours: 9,
        holiday_calendar: HolidayCalendar::None,
    };
    let (id, o) = db(&app, move |c| {
        let id = org::create(c, "Ny", &like)?;
        Ok((id, org::org(c, id)?))
    })
    .await;
    assert_ne!(id, 1);
    assert_eq!(o.id, id);
    assert_eq!(
        (
            o.name.as_str(),
            o.admin_sees_all,
            o.max_timer_hours,
            o.holiday_calendar
        ),
        ("Ny", false, 9, HolidayCalendar::None)
    );
    // The model is untouched, and the zone is the instance's.
    assert_eq!(app.count("SELECT COUNT(*) FROM organisations").await, 2);
    assert_eq!(db(&app, |c| org::org(c, 1)).await.name, "Punctual Puffin");
}

#[tokio::test]
async fn an_editor_with_org_admin_is_an_administrator_of_the_org() {
    let app = App::new().await;
    let alice = add_user(&app, "alice", "admin").await;
    let bob = add_user(&app, "bob", "editor").await;
    let carol = add_user(&app, "carol", "editor").await;
    db(&app, move |c| {
        for u in [alice, bob, carol] {
            org::ensure_member(c, u)?;
        }
        Ok(())
    })
    .await;
    let flags = || {
        db(&app, move |c| {
            Ok([alice, bob, carol].map(|u| org::member(c, u).unwrap().unwrap().is_admin))
        })
    };
    // Nobody is flagged: only the instance admin is an administrator.
    assert_eq!(flags().await, [true, false, false]);
    db(&app, move |c| org::set_org_admin(c, bob, true)).await;
    assert_eq!(flags().await, [true, true, false]);
    let stored: i64 = db(&app, move |c| {
        c.query_row(
            "SELECT org_admin FROM members WHERE user_id = ?1",
            [bob],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(stored, 1);
    db(&app, move |c| org::set_org_admin(c, bob, false)).await;
    assert_eq!(flags().await, [true, false, false]);
}

#[tokio::test]
async fn new_members_go_to_the_default_org() {
    let app = App::new().await;
    app.exec("INSERT INTO organisations (id, name) VALUES (2, 'Andre')".into())
        .await;
    let bob = add_user(&app, "bob", "editor").await;
    let m = db(&app, move |c| org::ensure_member(c, bob)).await;
    assert_eq!(m.org_id, org::DEFAULT_ORG_ID);
    assert_eq!(org::DEFAULT_ORG_ID, 1);
}

// ---------------------------------------------------------------------------
// The organisation follows the person
// ---------------------------------------------------------------------------

/// alice (administrator) in organisation 1, bob (editor) in a second one.
async fn two_orgs(app: &App) -> (i64, i64, i64) {
    let alice = add_user(app, "alice", "admin").await;
    let bob = add_user(app, "bob", "editor").await;
    let second = add_org(app, "Andre").await;
    put_in_org(app, bob, second, false).await;
    (alice, bob, second)
}

fn manual_input(project_id: Option<i64>) -> EntryInput {
    EntryInput {
        project_id,
        description: String::new(),
        start: "2026-03-29T08:00:00Z".parse().unwrap(),
        end: Some("2026-03-29T09:00:00Z".parse().unwrap()),
        tag_ids: Vec::new(),
    }
}

#[tokio::test]
async fn audit_rows_carry_the_org_they_are_given() {
    let app = App::new().await;
    let (_, bob, second) = two_orgs(&app).await;
    let id = db(&app, move |c| {
        record_at(
            c,
            second,
            t0(),
            Actor::System,
            Some(bob),
            Subject::Org(second),
            "x",
            None,
            None,
        )
    })
    .await;
    let org_id = db(&app, move |c| {
        c.query_row("SELECT org_id FROM audit_log WHERE id = ?1", [id], |r| {
            r.get::<_, i64>(0)
        })
    })
    .await;
    assert_eq!(org_id, second);
    // The organisation subject is the organisation's own id.
    let rows = db(&app, move |c| for_subject(c, Subject::Org(second))).await;
    assert_eq!((rows.len(), rows[0].subject_id), (1, second));
    let none = db(&app, |c| for_subject(c, Subject::Org(1))).await;
    assert!(none.is_empty());
}

#[tokio::test]
async fn an_entry_for_a_person_outside_the_org_is_refused() {
    let app = App::new().await;
    let (alice, bob, second) = two_orgs(&app).await;
    let input = manual_input(None);
    let (i1, i2) = (input.clone(), input.clone());
    // alice's organisation (1) has no bob.
    let refused = db(&app, move |c| {
        Ok(entries::insert(
            c,
            t0(),
            Actor::User(alice),
            1,
            bob,
            &i1,
            Source::Manual,
        ))
    })
    .await;
    assert!(matches!(refused, Err(EntryError::NotFound)), "{refused:?}");
    // Nothing was stored, and a person's own organisation works.
    assert_eq!(app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    let made = db(&app, move |c| {
        Ok(entries::insert(
            c,
            t0(),
            Actor::User(bob),
            second,
            bob,
            &i2,
            Source::Manual,
        ))
    })
    .await;
    let id = made.expect("bob's own organisation");
    let stored = db(&app, move |c| entries::get(c, second, id))
        .await
        .unwrap();
    assert_eq!(stored.org_id, second);
    // The audit row of the entry is in bob's organisation too.
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        second
    );
}

#[tokio::test]
async fn an_absence_for_a_person_outside_the_org_is_refused() {
    let app = App::new().await;
    let (alice, bob, second) = two_orgs(&app).await;
    let input = AbsenceInput {
        day: jiff::civil::date(2026, 3, 30),
        kind: AbsenceKind::Holiday,
        minutes: Some(450),
        full_day: false,
        note: String::new(),
    };
    let (single, range) = db(&app, move |c| {
        let member = org::ensure_member(c, bob)?;
        let first = org::org(c, 1)?;
        let single = absences::insert(c, t0(), Actor::User(alice), &first, bob, &input, &member);
        let range = absences::insert_range(
            c,
            t0(),
            Actor::User(alice),
            &first,
            bob,
            jiff::civil::date(2026, 3, 30),
            jiff::civil::date(2026, 3, 31),
            AbsenceKind::Holiday,
            "",
            &member,
        );
        Ok((single, range))
    })
    .await;
    assert!(matches!(single, Err(AbsenceError::NotFound)), "{single:?}");
    assert!(matches!(range, Err(AbsenceError::NotFound)), "{range:?}");
    assert_eq!(app.count("SELECT COUNT(*) FROM absences").await, 0);
    // In bob's own organisation it is stored there.
    let input = AbsenceInput {
        day: jiff::civil::date(2026, 3, 30),
        kind: AbsenceKind::Holiday,
        minutes: Some(450),
        full_day: false,
        note: String::new(),
    };
    db(&app, move |c| {
        let member = org::ensure_member(c, bob)?;
        let own = org::org(c, second)?;
        absences::insert(c, t0(), Actor::User(bob), &own, bob, &input, &member)
            .map(|_| ())
            .map_err(|e| rusqlite::Error::InvalidParameterName(format!("{e:?}")))
    })
    .await;
    assert_eq!(
        app.count("SELECT org_id FROM absences").await,
        second,
        "the absence is in bob's organisation"
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'absence'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'absence'")
            .await,
        second
    );
}

#[tokio::test]
async fn a_zone_is_made_in_its_persons_org() {
    let app = App::new().await;
    let (alice, bob, second) = two_orgs(&app).await;
    app.exec(format!(
        "INSERT INTO projects (org_id, name) VALUES (1, 'Praksis');
         INSERT INTO projects (org_id, name) VALUES ({second}, 'Kurs');
         INSERT INTO tags (org_id, name) VALUES (1, 'hjemme');
         INSERT INTO tags (org_id, name) VALUES ({second}, 'kveld');"
    ))
    .await;
    let (praksis, kurs) = (
        app.count("SELECT id FROM projects WHERE name = 'Praksis'")
            .await,
        app.count("SELECT id FROM projects WHERE name = 'Kurs'")
            .await,
    );
    let (hjemme, kveld) = (
        app.count("SELECT id FROM tags WHERE name = 'hjemme'").await,
        app.count("SELECT id FROM tags WHERE name = 'kveld'").await,
    );
    let make = |user: i64, project: i64, tag: i64| {
        let input = ZoneInput {
            project_id: Some(project),
            tag_ids: vec![tag],
            ..ZoneInput::new("Kontor")
        };
        db(&app, move |c| {
            Ok(zones::insert(c, t0(), Actor::User(user), user, &input))
        })
    };
    // bob's zone takes bob's organisation's project and tag ...
    let id = make(bob, kurs, kveld)
        .await
        .expect("bob's own organisation");
    let zone = db(&app, move |c| zones::get(c, id)).await.unwrap();
    assert_eq!(zone.org_id, second);
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'zone'")
            .await,
        second
    );
    // ... and refuses those of another organisation.
    assert!(matches!(
        make(bob, praksis, kveld).await,
        Err(ZoneError::UnknownProject)
    ));
    assert!(matches!(
        make(bob, kurs, hjemme).await,
        Err(ZoneError::UnknownTag)
    ));
    // alice's zone is in organisation 1.
    let id = make(alice, praksis, hjemme).await.unwrap();
    let zone = db(&app, move |c| zones::get(c, id)).await.unwrap();
    assert_eq!(zone.org_id, 1);
    // Changing a zone keeps checking against the zone's own organisation.
    let input = ZoneInput {
        project_id: Some(praksis),
        ..ZoneInput::new("Kontor")
    };
    let id = app
        .count("SELECT id FROM zones WHERE user_id = (SELECT id FROM users WHERE username = 'bob')")
        .await;
    let result = db(&app, move |c| {
        Ok(zones::update(c, t0(), Actor::User(bob), id, &input))
    })
    .await;
    assert!(
        matches!(result, Err(ZoneError::UnknownProject)),
        "{result:?}"
    );
}

#[tokio::test]
async fn key_audit_rows_follow_the_persons_org() {
    let app = App::new().await;
    let (_, bob, second) = two_orgs(&app).await;
    db(&app, move |c| {
        let new = keys::create(
            c,
            t0(),
            Actor::User(bob),
            bob,
            HookKind::Zone,
            "Home Assistant",
        )?;
        keys::revoke(c, t0(), Actor::User(bob), bob, new.id)?;
        Ok(())
    })
    .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'hook_key'")
            .await,
        2
    );
    let in_second = db(&app, move |c| {
        c.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'hook_key' AND org_id = ?1",
            [second],
            |r| r.get::<_, i64>(0),
        )
    })
    .await;
    assert_eq!(in_second, 2);
}

#[tokio::test]
async fn member_org_makes_the_row_and_finds_the_org() {
    let app = App::new().await;
    let (alice, bob, second) = two_orgs(&app).await;
    let fresh = add_user(&app, "carol", "editor").await;
    let (a, b, c3, none) = db(&app, move |c| {
        Ok((
            org::member_org(c, alice)?,
            org::member_org(c, bob)?,
            org::member_org(c, fresh)?,
            org::member_org(c, 9999).is_err(),
        ))
    })
    .await;
    assert_eq!((a, b, c3), (1, second, org::DEFAULT_ORG_ID));
    assert!(none, "a user that does not exist has no organisation");
    assert_eq!(
        app.count("SELECT COUNT(*) FROM members").await,
        3,
        "the missing member row was made"
    );
}

/// The audit rows of what is about a person's zone or data are in the
/// person's organisation.
#[tokio::test]
async fn zone_and_privacy_audit_rows_follow_the_persons_org() {
    let app = App::new().await;
    let (_, bob, second) = two_orgs(&app).await;
    let make = |name: &'static str| {
        let input = ZoneInput::new(name);
        db(&app, move |c| {
            Ok(zones::insert(c, t0(), Actor::User(bob), bob, &input).unwrap())
        })
    };
    let kept = make("Kontor").await;
    let gone = make("Hjemme").await;
    db(&app, move |c| {
        let input = ZoneInput::new("Kontor 2");
        zones::update(c, t0(), Actor::User(bob), kept, &input).unwrap();
        // No events or entries: the zone is removed.
        zones::delete(c, t0(), Actor::User(bob), gone).unwrap();
        // An entry makes the next delete a deactivation.
        c.execute(
            "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, zone_id)
             VALUES (?1, ?2, '2026-03-29T08:00:00Z', '2026-03-29T09:00:00Z', 'zone', ?3)",
            params![second, bob, kept],
        )?;
        zones::delete(c, t0(), Actor::User(bob), kept).unwrap();
        Ok(())
    })
    .await;
    for action in ["create", "update", "delete", "deactivate"] {
        let sql = format!(
            "SELECT org_id FROM audit_log WHERE subject_kind = 'zone' AND action = '{action}'"
        );
        let orgs = db(&app, move |c| {
            c.prepare(&sql)?
                .query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await;
        assert!(!orgs.is_empty(), "{action}: no audit row");
        assert!(orgs.iter().all(|o| *o == second), "{action}: {orgs:?}");
    }
    // Deleting the person's data records itself in the person's organisation.
    db(&app, move |c| {
        privacy::delete_person_data(c, t0(), Actor::User(bob), bob).map(|_| ())
    })
    .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'member'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'member'")
            .await,
        second
    );
}

#[tokio::test]
async fn a_persons_settings_are_saved_in_the_persons_org_only() {
    let app = App::new().await;
    let (alice, bob, second) = two_orgs(&app).await;
    app.exec(format!(
        "INSERT INTO projects (org_id, name) VALUES (1, 'Praksis');
         INSERT INTO projects (org_id, name) VALUES ({second}, 'Trening');"
    ))
    .await;
    let (praksis, trening) = (
        app.count("SELECT id FROM projects WHERE name = 'Praksis'")
            .await,
        app.count("SELECT id FROM projects WHERE name = 'Trening'")
            .await,
    );
    let today = jiff::civil::date(2026, 3, 30);
    let wanted = |project: Option<i64>, pinned: Vec<i64>| me::MySettings {
        weekly_target_min: Some(2250),
        vacation_days: Some(30),
        workout_project_id: project,
        pinned,
    };
    let (outside, outside_target, own_project, own_pin) = db(&app, move |c| {
        let w = wanted(None, vec![]);
        Ok((
            me::save(c, t0(), Actor::User(alice), 1, bob, today, &w),
            me::save_target_and_days(c, t0(), Actor::User(alice), 1, bob, today, Some(2250), None),
            // Another organisation's project, as workout project and as pin.
            me::save(
                c,
                t0(),
                Actor::User(bob),
                second,
                bob,
                today,
                &wanted(Some(praksis), vec![]),
            ),
            me::save(
                c,
                t0(),
                Actor::User(bob),
                second,
                bob,
                today,
                &wanted(None, vec![praksis]),
            ),
        ))
    })
    .await;
    assert!(matches!(outside, Err(me::MeError::NotFound)), "{outside:?}");
    assert!(
        matches!(outside_target, Err(me::MeError::NotFound)),
        "{outside_target:?}"
    );
    assert!(
        matches!(own_project, Err(me::MeError::UnknownProject)),
        "{own_project:?}"
    );
    assert!(
        matches!(own_pin, Err(me::MeError::UnknownProject)),
        "{own_pin:?}"
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM member_targets").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM audit_log").await, 0);
    // In bob's own organisation it is saved, and the audit row is there.
    db(&app, move |c| {
        me::save(
            c,
            t0(),
            Actor::User(bob),
            second,
            bob,
            today,
            &wanted(Some(trening), vec![trening]),
        )
        .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))
    })
    .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'member'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'member'")
            .await,
        second
    );
}
