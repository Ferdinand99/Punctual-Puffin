//! Zones in the database: the model, the event log and its outcomes, the
//! machine fed from the log, and the reconciler and ticker that turn it into
//! entries.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{App, add_org, add_user, put_in_org};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::{Clock, ManualClock};
use punctual_puffin::db::Source;
use punctual_puffin::entries::timer::{StopReason, start_timer, stop_timer};
use punctual_puffin::entries::{self, EntryInput, breaks};
use punctual_puffin::hooks::keys::{self, HookKind};
use punctual_puffin::zones::machine::{ACT_WINDOW, Derived, Kind, LOOKBACK, derive_window};
use punctual_puffin::zones::reconcile::{self, Report};
use punctual_puffin::zones::ticker::{self, TickReport};
use punctual_puffin::zones::{
    self, Deleted, MAX_AGE, MAX_AHEAD, Outcome, PUBLIC_ID_LEN, PUBLIC_ID_PREFIX, Zone, ZoneError,
    ZoneInput,
};
use rusqlite::{Connection, params};

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn oslo() -> TimeZone {
    TimeZone::get("Europe/Oslo").unwrap()
}

/// Thursday 2026-12-10, 12:00 in Oslo.
fn noon() -> Timestamp {
    utc("2026-12-10T11:00:00Z")
}

async fn app() -> (App, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(noon()));
    (App::with_clock(clock.clone()).await, clock)
}

async fn db<T, F>(app: &App, f: F) -> T
where
    F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    T: Send + 'static,
{
    app.puffin.core.with_conn(f).await.unwrap()
}

async fn project(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        c.execute(
            "INSERT INTO projects (org_id, name) VALUES (1, ?1)",
            params![name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn tag(app: &App, name: &'static str) -> i64 {
    db(app, move |c| {
        c.execute(
            "INSERT INTO tags (org_id, name) VALUES (1, ?1)",
            params![name],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

async fn insert(app: &App, user: i64, input: ZoneInput) -> Result<i64, ZoneError> {
    db(app, move |c| {
        Ok(zones::insert(c, noon(), Actor::User(user), user, &input))
    })
    .await
}

async fn get(app: &App, id: i64) -> Option<Zone> {
    db(app, move |c| zones::get(c, id)).await
}

async fn zone_for(app: &App, user: i64) -> Zone {
    let id = insert(app, user, ZoneInput::new("Office")).await.unwrap();
    get(app, id).await.unwrap()
}

#[tokio::test]
async fn zone_round_trip_with_project_and_tags() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let t1 = tag(&app, "onsite").await;
    let t2 = tag(&app, "morning").await;
    let input = ZoneInput {
        project_id: Some(praksis),
        enter_delay_s: 120,
        leave_grace_s: 900,
        max_open_h: 10,
        close_at_midnight: false,
        tag_ids: vec![t2, t1, t2],
        ..ZoneInput::new("  Workplace  ")
    };
    let id = insert(&app, alice, input).await.unwrap();
    let zone = get(&app, id).await.unwrap();
    assert_eq!(zone.id, id);
    assert_eq!(zone.org_id, 1);
    assert_eq!(zone.user_id, alice);
    assert_eq!(zone.name, "Workplace");
    assert_eq!(zone.project_id, Some(praksis));
    assert_eq!(
        (zone.enter_delay_s, zone.leave_grace_s, zone.max_open_h),
        (120, 900, 10)
    );
    assert!(!zone.close_at_midnight);
    assert!(zone.active);
    let mut want_tags = vec![t1, t2];
    want_tags.sort_unstable();
    assert_eq!(zone.tag_ids, want_tags);
    let body = zone.public_id.strip_prefix(PUBLIC_ID_PREFIX).unwrap();
    assert_eq!(body.len(), PUBLIC_ID_LEN);
    assert!(body.bytes().all(|b| b.is_ascii_alphanumeric()));
}

#[tokio::test]
async fn standard_input_gets_the_standard_rules() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let rules = zones::rules(&zone, oslo());
    assert_eq!(rules.enter_delay, SignedDuration::from_secs(180));
    assert_eq!(rules.leave_grace, SignedDuration::from_secs(600));
    assert_eq!(rules.max_open, SignedDuration::from_hours(12));
    assert!(rules.close_at_midnight);
    assert_eq!(zone.project_id, None);
    assert!(zone.tag_ids.is_empty());
}

#[tokio::test]
async fn rules_follow_the_zone() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let input = ZoneInput {
        enter_delay_s: 0,
        leave_grace_s: 7200,
        max_open_h: 24,
        close_at_midnight: false,
        ..ZoneInput::new("Gym")
    };
    let id = insert(&app, alice, input).await.unwrap();
    let rules = zones::rules(&get(&app, id).await.unwrap(), oslo());
    assert_eq!(rules.enter_delay, SignedDuration::ZERO);
    assert_eq!(rules.leave_grace, SignedDuration::from_hours(2));
    assert_eq!(rules.max_open, SignedDuration::from_hours(24));
    assert!(!rules.close_at_midnight);
}

#[tokio::test]
async fn invalid_input_is_refused_and_writes_nothing() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let base = ZoneInput::new("Office");
    let cases: Vec<(ZoneInput, &str)> = vec![
        (ZoneInput::new(""), "NameEmpty"),
        (ZoneInput::new("   "), "NameEmpty"),
        (ZoneInput::new("x".repeat(101)), "NameTooLong"),
        (
            ZoneInput {
                enter_delay_s: -1,
                ..base.clone()
            },
            "EnterDelayOutOfRange",
        ),
        (
            ZoneInput {
                enter_delay_s: 3601,
                ..base.clone()
            },
            "EnterDelayOutOfRange",
        ),
        (
            ZoneInput {
                leave_grace_s: -1,
                ..base.clone()
            },
            "LeaveGraceOutOfRange",
        ),
        (
            ZoneInput {
                leave_grace_s: 7201,
                ..base.clone()
            },
            "LeaveGraceOutOfRange",
        ),
        (
            ZoneInput {
                max_open_h: 0,
                ..base.clone()
            },
            "MaxOpenOutOfRange",
        ),
        (
            ZoneInput {
                max_open_h: 25,
                ..base.clone()
            },
            "MaxOpenOutOfRange",
        ),
        (
            ZoneInput {
                project_id: Some(999),
                ..base.clone()
            },
            "UnknownProject",
        ),
        (
            ZoneInput {
                tag_ids: vec![999],
                ..base.clone()
            },
            "UnknownTag",
        ),
    ];
    for (input, want) in cases {
        let shown = format!("{input:?}");
        let err = insert(&app, alice, input).await.unwrap_err();
        assert_eq!(format!("{err:?}"), want, "{shown}");
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM audit_log").await, 0);
    // A name of exactly 100 characters (not bytes) is fine.
    insert(&app, alice, ZoneInput::new("ø".repeat(100)))
        .await
        .unwrap();
}

#[tokio::test]
async fn public_ids_are_unique() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    for _ in 0..50 {
        insert(&app, alice, ZoneInput::new("Office")).await.unwrap();
    }
    assert_eq!(
        app.count("SELECT COUNT(DISTINCT public_id) FROM zones")
            .await,
        50
    );
}

#[tokio::test]
async fn update_changes_settings_and_tags_but_not_person_or_public_id() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let admin = add_user(&app, "root", "admin").await;
    let praksis = project(&app, "Praksis").await;
    let t1 = tag(&app, "onsite").await;
    let before = zone_for(&app, alice).await;
    clock.advance(SignedDuration::from_secs(60));
    let at = clock.now();
    let input = ZoneInput {
        project_id: Some(praksis),
        active: false,
        tag_ids: vec![t1],
        ..ZoneInput::new("Workplace")
    };
    let id = before.id;
    db(&app, move |c| {
        zones::update(c, at, Actor::User(admin), id, &input).unwrap();
        Ok(())
    })
    .await;
    let after = get(&app, id).await.unwrap();
    assert_eq!(after.name, "Workplace");
    assert_eq!(after.project_id, Some(praksis));
    assert!(!after.active);
    assert_eq!(after.tag_ids, vec![t1]);
    assert_eq!(after.user_id, alice);
    assert_eq!(after.public_id, before.public_id);

    let log = db(&app, move |c| for_subject(c, Subject::Zone(id))).await;
    let actions: Vec<_> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "update"]);
    let upd = &log[1];
    assert_eq!(upd.at, at, "the audit row uses the app clock");
    assert_eq!(upd.actor_user_id, Some(admin));
    assert_eq!(upd.subject_user_id, Some(alice));
    assert_eq!(upd.before.as_ref().unwrap()["name"], "Office");
    assert_eq!(upd.after.as_ref().unwrap()["name"], "Workplace");
    assert_eq!(
        upd.after.as_ref().unwrap()["tag_ids"],
        serde_json::json!([t1])
    );

    // Removing every tag.
    let input = ZoneInput::new("Workplace");
    db(&app, move |c| {
        zones::update(c, at, Actor::User(alice), id, &input).unwrap();
        Ok(())
    })
    .await;
    assert!(get(&app, id).await.unwrap().tag_ids.is_empty());
}

#[tokio::test]
async fn invalid_update_leaves_the_zone_as_it_was() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let before = zone_for(&app, alice).await;
    let id = before.id;
    let err = db(&app, move |c| {
        Ok(zones::update(
            c,
            noon(),
            Actor::User(alice),
            id,
            &ZoneInput {
                tag_ids: vec![999],
                ..ZoneInput::new("Changed")
            },
        ))
    })
    .await
    .unwrap_err();
    assert!(matches!(err, ZoneError::UnknownTag));
    assert_eq!(get(&app, id).await.unwrap(), before);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE action = 'update'")
            .await,
        0
    );
}

#[tokio::test]
async fn update_and_delete_of_a_missing_zone_are_not_found() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let (upd, del) = db(&app, move |c| {
        Ok((
            zones::update(c, noon(), Actor::User(alice), 42, &ZoneInput::new("x")),
            zones::delete(c, noon(), Actor::User(alice), 42),
        ))
    })
    .await;
    assert!(matches!(upd, Err(ZoneError::NotFound)));
    assert!(matches!(del, Err(ZoneError::NotFound)));
}

#[tokio::test]
async fn delete_of_an_unused_zone_removes_it_and_audits_it() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let id = zone.id;
    let done = db(&app, move |c| {
        Ok(zones::delete(c, noon(), Actor::System, id).unwrap())
    })
    .await;
    assert_eq!(done, Deleted::Removed);
    assert_eq!(get(&app, id).await, None);
    let log = db(&app, move |c| for_subject(c, Subject::Zone(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "delete");
    assert_eq!(last.actor_user_id, None);
    assert_eq!(last.before.as_ref().unwrap()["name"], "Office");
    assert!(last.after.is_none());
}

#[tokio::test]
async fn delete_of_a_zone_with_events_switches_it_off_and_keeps_the_log() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let id = zone.id;
    let pid = zone.public_id.clone();
    let (done, by_pid) = db(&app, move |c| {
        // A rejected event counts too: the log is the record.
        zones::record_event(
            c,
            &zone,
            None,
            Kind::Enter,
            noon() + SignedDuration::from_hours(5),
            noon(),
            None,
        )?;
        let done = zones::delete(c, noon(), Actor::User(alice), id).unwrap();
        Ok((done, zones::get_by_public_id(c, alice, &pid)?))
    })
    .await;
    assert_eq!(done, Deleted::Deactivated);
    let kept = get(&app, id).await.unwrap();
    assert!(!kept.active);
    assert_eq!(by_pid, None, "a switched-off zone takes no events");
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_events").await, 1);
    let log = db(&app, move |c| for_subject(c, Subject::Zone(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "deactivate");
    assert_eq!(last.before.as_ref().unwrap()["active"], true);
    assert_eq!(last.after.as_ref().unwrap()["active"], false);
}

#[tokio::test]
async fn delete_of_a_zone_with_entries_switches_it_off() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let id = zone.id;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, start_at, end_at, source, zone_id)
         VALUES (1, {alice}, '2026-12-10T07:00:00Z', '2026-12-10T15:00:00Z', 'zone', {id})"
    ))
    .await;
    let done = db(&app, move |c| {
        Ok(zones::delete(c, noon(), Actor::User(alice), id).unwrap())
    })
    .await;
    assert_eq!(done, Deleted::Deactivated);
    assert!(!get(&app, id).await.unwrap().active);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE zone_id IS NOT NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn zone_writes_are_one_unit_inside_the_callers_transaction() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let (refused, autocommit) = db(&app, move |c| {
        // A refused insert leaves no savepoint open behind it.
        let refused = zones::insert(c, noon(), Actor::User(alice), alice, &ZoneInput::new(""));
        let autocommit = c.is_autocommit();
        // Inside a transaction the caller rolls back, nothing stays.
        let tx = c.transaction()?;
        zones::insert(
            &tx,
            noon(),
            Actor::User(alice),
            alice,
            &ZoneInput::new("Office"),
        )
        .unwrap();
        drop(tx);
        Ok((refused.is_err(), autocommit))
    })
    .await;
    assert!(refused);
    assert!(autocommit);
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM audit_log").await, 0);
    // A refused write inside the caller's transaction keeps what the caller
    // wrote before it.
    let kept = db(&app, move |c| {
        let tx = c.transaction()?;
        let first = zones::insert(
            &tx,
            noon(),
            Actor::User(alice),
            alice,
            &ZoneInput::new("Office"),
        )
        .unwrap();
        let second = zones::insert(&tx, noon(), Actor::User(alice), alice, &ZoneInput::new(" "));
        tx.commit()?;
        Ok((first, second.is_err()))
    })
    .await;
    assert!(kept.1);
    assert!(get(&app, kept.0).await.is_some());
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 1);
}

#[tokio::test]
async fn list_for_user_is_own_zones_by_name() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    for name in ["office", "Bakery", "Course"] {
        insert(&app, alice, ZoneInput::new(name)).await.unwrap();
    }
    let inactive = ZoneInput {
        active: false,
        ..ZoneInput::new("Archive")
    };
    insert(&app, alice, inactive).await.unwrap();
    insert(&app, bob, ZoneInput::new("Bob's")).await.unwrap();
    let names: Vec<String> = db(&app, move |c| zones::list_for_user(c, alice))
        .await
        .into_iter()
        .map(|z| z.name)
        .collect();
    assert_eq!(names, ["Archive", "Bakery", "Course", "office"]);
}

#[tokio::test]
async fn get_by_public_id_only_finds_own_active_zones() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    let zone = zone_for(&app, alice).await;
    let pid = zone.public_id.clone();
    let id = zone.id;
    let (own, other, unknown) = db(&app, move |c| {
        Ok((
            zones::get_by_public_id(c, alice, &pid)?,
            zones::get_by_public_id(c, bob, &pid)?,
            zones::get_by_public_id(c, alice, "pz_0000000000000000")?,
        ))
    })
    .await;
    assert_eq!(own, Some(zone.clone()));
    assert_eq!(other, None);
    assert_eq!(unknown, None);

    let pid = zone.public_id.clone();
    let off = db(&app, move |c| {
        zones::update(
            c,
            noon(),
            Actor::User(alice),
            id,
            &ZoneInput {
                active: false,
                ..ZoneInput::new("Office")
            },
        )
        .unwrap();
        zones::get_by_public_id(c, alice, &pid)
    })
    .await;
    assert_eq!(off, None);
}

async fn record(
    app: &App,
    zone: &Zone,
    kind: Kind,
    at: Timestamp,
    received: Timestamp,
    event_id: Option<&'static str>,
) -> Outcome {
    let zone = zone.clone();
    db(app, move |c| {
        zones::record_event(c, &zone, None, kind, at, received, event_id)
    })
    .await
}

async fn outcomes(app: &App) -> Vec<(String, String, Option<String>, String)> {
    db(app, |c| {
        let mut stmt =
            c.prepare("SELECT kind, occurred_at, event_id, outcome FROM zone_events ORDER BY id")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
    })
    .await
}

#[tokio::test]
async fn record_event_logs_every_event_with_its_outcome() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let at = utc("2026-12-10T07:00:00Z");
    let got = [
        record(&app, &zone, Kind::Enter, at, noon(), Some("ev-1")).await,
        // The same delivery again.
        record(&app, &zone, Kind::Enter, at, noon(), Some("ev-1")).await,
        // Same event id, other kind: the id was reused, kept out and logged.
        record(&app, &zone, Kind::Leave, at, noon(), Some("ev-1")).await,
        // Same event id, same kind, other time: also a reused id.
        record(
            &app,
            &zone,
            Kind::Enter,
            at + SignedDuration::from_secs(5),
            noon(),
            Some("ev-1"),
        )
        .await,
        // Same kind and time, other id (or none): a copy.
        record(&app, &zone, Kind::Enter, at, noon(), Some("ev-2")).await,
        record(&app, &zone, Kind::Enter, at, noon(), None).await,
        // Same time, other kind: a new event.
        record(&app, &zone, Kind::Leave, at, noon(), None).await,
    ];
    assert_eq!(
        got,
        [
            Outcome::Recorded,
            Outcome::Duplicate,
            Outcome::Conflict,
            Outcome::Conflict,
            Outcome::Duplicate,
            Outcome::Duplicate,
            Outcome::Recorded,
        ]
    );
    let log = outcomes(&app).await;
    assert_eq!(log.len(), 7, "rejected events are logged too");
    assert_eq!(
        log[0],
        (
            "enter".into(),
            "2026-12-10T07:00:00Z".into(),
            Some("ev-1".into()),
            "recorded".into()
        )
    );
    assert_eq!(
        log[2],
        (
            "leave".into(),
            "2026-12-10T07:00:00Z".into(),
            Some("ev-1".into()),
            "conflict".into()
        )
    );
}

#[tokio::test]
async fn record_event_rejects_too_old_and_future_events() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let now = noon();
    let second = SignedDuration::from_secs(1);
    let cases = [
        (now - MAX_AGE - second, Outcome::TooOld),
        (now - MAX_AGE, Outcome::Recorded),
        (now + MAX_AHEAD, Outcome::Recorded),
        (now + MAX_AHEAD + second, Outcome::InFuture),
        (now + SignedDuration::from_hours(24), Outcome::InFuture),
    ];
    for (at, want) in cases {
        assert_eq!(
            record(&app, &zone, Kind::Enter, at, now, None).await,
            want,
            "{at}"
        );
    }
    assert_eq!(MAX_AGE, SignedDuration::from_hours(7 * 24));
    assert_eq!(MAX_AGE, ACT_WINDOW);
    let log = outcomes(&app).await;
    let stored: Vec<&str> = log.iter().map(|r| r.3.as_str()).collect();
    assert_eq!(
        stored,
        ["too_old", "recorded", "recorded", "in_future", "in_future"]
    );
}

#[tokio::test]
async fn an_event_accepted_at_the_age_limit_is_in_the_loaded_log() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let at = noon() - MAX_AGE;
    assert_eq!(
        record(&app, &zone, Kind::Enter, at, noon(), None).await,
        Outcome::Recorded
    );
    // A day later the machine still reads it (the lookback is longer than
    // the age limit).
    clock.advance(SignedDuration::from_hours(24));
    let since = clock.now() - LOOKBACK;
    let id = zone.id;
    let events = db(&app, move |c| zones::recorded_events(c, id, since)).await;
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn a_rejected_event_does_not_block_the_same_event_later() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let at = noon() + SignedDuration::from_hours(1);
    // Came in an hour early (a clock that was off), then again on time.
    assert_eq!(
        record(&app, &zone, Kind::Enter, at, noon(), Some("ev-9")).await,
        Outcome::InFuture
    );
    assert_eq!(
        record(&app, &zone, Kind::Enter, at, at, Some("ev-9")).await,
        Outcome::Recorded
    );
}

#[tokio::test]
async fn record_event_stores_whole_seconds_and_treats_an_empty_id_as_none() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let at = utc("2026-12-10T07:00:00.750Z");
    assert_eq!(
        record(&app, &zone, Kind::Enter, at, noon(), Some("")).await,
        Outcome::Recorded
    );
    // The same second is the same event.
    assert_eq!(
        record(
            &app,
            &zone,
            Kind::Enter,
            utc("2026-12-10T07:00:00Z"),
            noon(),
            Some("")
        )
        .await,
        Outcome::Duplicate
    );
    let log = outcomes(&app).await;
    assert_eq!(log[0].1, "2026-12-10T07:00:00Z");
    assert_eq!(log[0].2, None);
}

#[tokio::test]
async fn events_of_one_zone_do_not_dedupe_another() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let a = zone_for(&app, alice).await;
    let b = zone_for(&app, alice).await;
    let at = utc("2026-12-10T07:00:00Z");
    assert_eq!(
        record(&app, &a, Kind::Enter, at, noon(), Some("ev-1")).await,
        Outcome::Recorded
    );
    assert_eq!(
        record(&app, &b, Kind::Enter, at, noon(), Some("ev-1")).await,
        Outcome::Recorded
    );
}

#[tokio::test]
async fn recorded_events_feed_the_machine_in_any_arrival_order() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    let now = utc("2026-12-10T16:00:00Z");
    // Leave (16:00 local) arrives before enter (08:00 local), with copies
    // and one rejected event in between.
    let leave = utc("2026-12-10T15:00:00Z");
    let enter = utc("2026-12-10T07:00:00Z");
    record(&app, &zone, Kind::Leave, leave, now, Some("b")).await;
    record(&app, &zone, Kind::Enter, enter, now, Some("a")).await;
    record(&app, &zone, Kind::Enter, enter, now, Some("a")).await;
    record(
        &app,
        &zone,
        Kind::Enter,
        now + SignedDuration::from_hours(2),
        now,
        None,
    )
    .await;
    let id = zone.id;
    let since = now - LOOKBACK;
    let events = db(&app, move |c| zones::recorded_events(c, id, since)).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].at, enter);
    assert_eq!(events[0].kind, Kind::Enter);
    let rules = zones::rules(&zone, oslo());
    assert_eq!(
        derive_window(&events, &rules, now),
        vec![Derived {
            start: enter,
            end: Some(leave),
            auto_closed: false,
        }]
    );
    // Events before `since` are left out.
    let later = db(&app, move |c| zones::recorded_events(c, id, leave)).await;
    assert_eq!(later.len(), 1);
    assert_eq!(later[0].kind, Kind::Leave);
}

#[tokio::test]
async fn deleting_the_person_removes_their_zones_and_events() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_for(&app, alice).await;
    record(&app, &zone, Kind::Enter, noon(), noon(), None).await;
    app.exec(format!("DELETE FROM users WHERE id = {alice}"))
        .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM zones").await, 0);
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_events").await, 0);
}

// Reconcile and ticker: entries from the log, on the manual clock.

/// A local time in Oslo, e.g. `2026-12-10T08:00`.
fn local(s: &str) -> Timestamp {
    s.parse::<jiff::civil::DateTime>()
        .unwrap()
        .to_zoned_datetime(oslo())
        .unwrap()
        .timestamp()
}

/// A local time on Thursday 2026-12-10, e.g. `08:00` or `08:00:30`.
fn thu(hm: &str) -> Timestamp {
    local(&format!("2026-12-10T{hm}"))
}

/// A zone for `user` with `input`, made well before the stays of the
/// tests (it makes entries from then on).
async fn zone_with(app: &App, user: i64, input: ZoneInput) -> Zone {
    let id = db(app, move |c| {
        Ok(zones::insert(
            c,
            utc("2026-11-01T00:00:00Z"),
            Actor::User(user),
            user,
            &input,
        )
        .unwrap())
    })
    .await;
    get(app, id).await.unwrap()
}

/// A zone with the standard rules, linked to `project`.
async fn work_zone(app: &App, user: i64, project: i64) -> Zone {
    zone_with(
        app,
        user,
        ZoneInput {
            project_id: Some(project),
            ..ZoneInput::new("Workplace")
        },
    )
    .await
}

/// Records an event that comes in as it happens.
async fn ev(app: &App, zone: &Zone, kind: Kind, at: Timestamp) {
    assert_eq!(
        record(app, zone, kind, at, at, None).await,
        Outcome::Recorded
    );
}

/// Records an event that comes in at `received`.
async fn late(app: &App, zone: &Zone, kind: Kind, at: Timestamp, received: Timestamp) {
    assert_eq!(
        record(app, zone, kind, at, received, None).await,
        Outcome::Recorded
    );
}

/// Sets the clock to `at` and runs one tick.
async fn tick(app: &App, clock: &ManualClock, at: Timestamp) -> TickReport {
    clock.set(at);
    ticker::tick(&app.puffin).await.unwrap()
}

/// Reconciles `zone` alone at `now`.
async fn reconcile_at(app: &App, zone: &Zone, now: Timestamp) -> Report {
    let zone = zone.clone();
    db(app, move |c| {
        reconcile::reconcile(c, &zone, &zones::rules(&zone, oslo()), now)
    })
    .await
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: i64,
    start: Timestamp,
    end: Option<Timestamp>,
    source: String,
    status: String,
    reason: Option<String>,
    locked: bool,
    project_id: Option<i64>,
    zone_id: Option<i64>,
}

/// The person's entries, oldest first.
async fn rows(app: &App, user: i64) -> Vec<Row> {
    db(app, move |c| {
        let mut stmt = c.prepare(
            "SELECT id, start_at, end_at, source, status, review_reason, locked, project_id,
                    zone_id
               FROM time_entries WHERE user_id = ?1 ORDER BY start_at, id",
        )?;
        stmt.query_map([user], |r| {
            Ok(Row {
                id: r.get(0)?,
                start: r.get::<_, String>(1)?.parse().unwrap(),
                end: r.get::<_, Option<String>>(2)?.map(|s| s.parse().unwrap()),
                source: r.get(3)?,
                status: r.get(4)?,
                reason: r.get(5)?,
                locked: r.get(6)?,
                project_id: r.get(7)?,
                zone_id: r.get(8)?,
            })
        })?
        .collect()
    })
    .await
}

/// `(start, end, status, reason)` of each of the person's entries.
async fn spans(
    app: &App,
    user: i64,
) -> Vec<(Timestamp, Option<Timestamp>, String, Option<String>)> {
    rows(app, user)
        .await
        .into_iter()
        .map(|r| (r.start, r.end, r.status, r.reason))
        .collect()
}

fn ok(
    start: Timestamp,
    end: Option<Timestamp>,
) -> (Timestamp, Option<Timestamp>, String, Option<String>) {
    (start, end, "ok".into(), None)
}

fn review(
    start: Timestamp,
    end: Option<Timestamp>,
    reason: &str,
) -> (Timestamp, Option<Timestamp>, String, Option<String>) {
    (start, end, "needs_review".into(), Some(reason.into()))
}

/// The person approves entry `id` at `at` (what the review page will do).
async fn approve(app: &App, id: i64, at: Timestamp) {
    app.exec(format!(
        "UPDATE time_entries SET status = 'ok', review_reason = NULL, updated_at = '{}'
          WHERE id = {id}",
        at.strftime("%Y-%m-%dT%H:%M:%SZ")
    ))
    .await;
}

const NOTHING: Report = Report {
    created: 0,
    updated: 0,
    flagged: 0,
};

#[tokio::test]
async fn zone_without_project_never_starts_work() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let zone = zone_with(&app, alice, ZoneInput::new("Hjemme")).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    let report = tick(&app, &clock, thu("12:00")).await;
    assert_eq!(report.entries, NOTHING);
    assert!(rows(&app, alice).await.is_empty());
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_events").await, 1);
    // Reconciling it directly does nothing either.
    assert_eq!(reconcile_at(&app, &zone, thu("12:00")).await, NOTHING);
}

#[tokio::test]
async fn zone_named_home_works_only_when_linked() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let hjemmearbeid = project(&app, "Hjemmearbeid").await;
    let t = tag(&app, "remote").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(hjemmearbeid),
            tag_ids: vec![t],
            ..ZoneInput::new("Hjemme")
        },
    )
    .await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    let report = tick(&app, &clock, thu("12:00")).await;
    assert_eq!(report.zones, 1);
    assert_eq!(report.entries.created, 1);
    let got = rows(&app, alice).await;
    assert_eq!(got.len(), 1);
    let e = &got[0];
    assert_eq!((e.start, e.end), (thu("08:00"), None));
    assert_eq!((e.source.as_str(), e.status.as_str()), ("zone", "ok"));
    assert_eq!(e.project_id, Some(hjemmearbeid));
    assert_eq!(e.zone_id, Some(zone.id));
    assert!(!e.locked);
    let id = e.id;
    let tags = db(&app, move |c| entries::tag_ids(c, id)).await;
    assert_eq!(tags, vec![t]);
    let log = db(&app, move |c| for_subject(c, Subject::Entry(id))).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, "create");
    assert_eq!(log[0].actor_user_id, None);
    assert_eq!(log[0].at, thu("12:00"));
}

#[tokio::test]
async fn zone_start_stops_running_timer() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let timer = db(&app, move |c| {
        Ok(start_timer(
            c,
            thu("07:00"),
            Actor::User(alice),
            1,
            alice,
            Some(kurs),
            "",
        )
        .unwrap())
    })
    .await
    .entry_id;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    let report = tick(&app, &clock, thu("08:03")).await;
    assert_eq!(
        report.entries,
        Report {
            created: 1,
            updated: 1,
            flagged: 0
        }
    );
    let got = rows(&app, alice).await;
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].id, timer);
    assert_eq!(
        (got[0].start, got[0].end),
        (thu("07:00"), Some(thu("08:00")))
    );
    assert_eq!(got[0].status, "needs_review");
    assert_eq!(got[0].reason.as_deref(), Some("stopped_by_other"));
    assert!(got[0].locked);
    assert_eq!(got[1].source, "zone");
    assert_eq!((got[1].start, got[1].end), (thu("08:00"), None));
    // The stop is written at the tick's time, by the system.
    let log = db(&app, move |c| for_subject(c, Subject::Entry(timer))).await;
    let stop = log.last().unwrap();
    assert_eq!(stop.action, "stop");
    assert_eq!((stop.at, stop.actor_user_id), (thu("08:03"), None));
    assert_eq!(tick(&app, &clock, thu("08:04")).await.entries, NOTHING);
}

#[tokio::test]
async fn zone_start_in_the_same_second_as_a_timer_never_gives_zero_length() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let timer = db(&app, move |c| {
        Ok(start_timer(
            c,
            thu("08:00"),
            Actor::User(alice),
            1,
            alice,
            Some(praksis),
            "",
        )
        .unwrap())
    })
    .await
    .entry_id;
    let zone = work_zone(&app, alice, praksis).await;
    // The enter is from the same second; it comes in half a minute later.
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("08:00:30")).await;
    let report = tick(&app, &clock, thu("08:03")).await;
    assert_eq!(
        report.entries,
        Report {
            created: 0,
            updated: 0,
            flagged: 1
        }
    );
    // The timer runs on (not stopped at its own start, not dropped), and
    // the zone made nothing over it: the timer is marked instead.
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), None, "possible_duplicate")]
    );
    assert_eq!(rows(&app, alice).await[0].id, timer);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE end_at <= start_at")
            .await,
        0
    );
    assert_eq!(tick(&app, &clock, thu("08:04")).await.entries, NOTHING);
    // Approved, it stays approved while nothing new comes in.
    approve(&app, timer, thu("08:10")).await;
    assert_eq!(tick(&app, &clock, thu("08:20")).await.entries, NOTHING);
    assert_eq!(spans(&app, alice).await, vec![ok(thu("08:00"), None)]);
}

#[tokio::test]
async fn ticker_starts_after_dwell() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    let report = tick(&app, &clock, thu("08:02")).await;
    assert_eq!(report.entries, NOTHING);
    assert!(rows(&app, alice).await.is_empty());
    let report = tick(&app, &clock, thu("08:03")).await;
    assert_eq!(report.entries.created, 1);
    assert_eq!(spans(&app, alice).await, vec![ok(thu("08:00"), None)]);
    // Out at 16:00: open during the grace, closed at the leave after it.
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    assert_eq!(tick(&app, &clock, thu("16:05")).await.entries, NOTHING);
    assert_eq!(tick(&app, &clock, thu("16:10")).await.entries.updated, 1);
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("08:00"), Some(thu("16:00")))]
    );
}

#[tokio::test]
async fn late_leave_after_auto_close_corrects_end() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    tick(&app, &clock, thu("21:00")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("20:00")), "auto_closed")]
    );
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("21:05")).await;
    let report = tick(&app, &clock, thu("21:05")).await;
    assert_eq!(report.entries.updated, 1);
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("16:00")), "late_event")]
    );
    assert!(!rows(&app, alice).await[0].locked);
    assert_eq!(tick(&app, &clock, thu("21:06")).await.entries, NOTHING);
}

#[tokio::test]
async fn late_leave_shows_a_drive_by() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    // The leave at 08:02 comes in late: it was a drive-by. The entry is
    // kept (never deleted), closed at the leave and marked.
    late(&app, &zone, Kind::Leave, thu("08:02"), thu("08:05")).await;
    assert_eq!(tick(&app, &clock, thu("08:05")).await.entries.updated, 1);
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("08:02")), "late_event")]
    );
    assert_eq!(tick(&app, &clock, thu("09:00")).await.entries, NOTHING);
    // Approved: not flagged again.
    let id = rows(&app, alice).await[0].id;
    approve(&app, id, thu("09:10")).await;
    assert_eq!(tick(&app, &clock, thu("09:20")).await.entries, NOTHING);
}

#[tokio::test]
async fn late_drive_by_then_a_new_stay() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    // The phone was offline: the leave at 08:02 and a new enter at 09:00
    // come in together, after a real stay has started.
    late(&app, &zone, Kind::Leave, thu("08:02"), thu("09:05")).await;
    late(&app, &zone, Kind::Enter, thu("09:00"), thu("09:05")).await;
    let report = tick(&app, &clock, thu("09:05")).await;
    assert_eq!(
        report.entries,
        Report {
            created: 1,
            updated: 1,
            flagged: 0
        }
    );
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("08:02")), "late_event"),
            ok(thu("09:00"), None),
        ]
    );
    // Much later, a late leave of a drive-by past the deadline still ends
    // the entry at the leave.
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    ev(&app, &zone, Kind::Enter, thu("17:00")).await;
    tick(&app, &clock, thu("17:03")).await;
    late(
        &app,
        &zone,
        Kind::Leave,
        thu("17:01"),
        local("2026-12-11T01:00"),
    )
    .await;
    tick(&app, &clock, local("2026-12-11T01:00")).await;
    assert_eq!(
        spans(&app, alice).await[2],
        review(thu("17:00"), Some(thu("17:01")), "late_event")
    );
}

#[tokio::test]
async fn locked_entry_never_changed() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("21:00")).await;
    let id = rows(&app, alice).await[0].id;
    // The person corrects the auto-closed entry: it is theirs now.
    db(&app, move |c| {
        let input = EntryInput {
            project_id: Some(praksis),
            description: String::new(),
            start: thu("08:00"),
            end: Some(thu("16:30")),
            tag_ids: Vec::new(),
        };
        entries::update(c, thu("21:10"), Actor::User(alice), 1, id, &input).unwrap();
        Ok(())
    })
    .await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("21:20")).await;
    assert_eq!(tick(&app, &clock, thu("21:20")).await.entries, NOTHING);
    let got = rows(&app, alice).await;
    assert_eq!(got.len(), 1);
    assert_eq!(
        (got[0].start, got[0].end),
        (thu("08:00"), Some(thu("16:30")))
    );
    assert!(got[0].locked);
    // It already needed a look: the first reason stays.
    assert_eq!(got[0].reason.as_deref(), Some("auto_closed"));

    // Approved, it stays approved while nothing new comes in.
    approve(&app, id, thu("21:30")).await;
    assert_eq!(tick(&app, &clock, thu("21:35")).await.entries, NOTHING);
    // A later event that has the person inside for longer leaves their
    // shorter entry alone.
    late(&app, &zone, Kind::Enter, thu("16:05"), thu("21:36")).await;
    assert_eq!(tick(&app, &clock, thu("21:36")).await.entries, NOTHING);
    // One that has them out earlier flags it, once; the times stay theirs.
    late(&app, &zone, Kind::Leave, thu("12:00"), thu("21:40")).await;
    late(&app, &zone, Kind::Enter, thu("12:30"), thu("21:40")).await;
    let report = tick(&app, &clock, thu("21:40")).await;
    assert_eq!(report.entries.flagged, 1);
    // The log now has a second stay from 12:30 that is still open (the
    // enter at 16:05 has no leave): what is left of it after the person's
    // entry becomes an entry marked for review.
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("16:30")), "late_event"),
            review(thu("16:30"), None, "possible_duplicate"),
        ]
    );
    assert!(rows(&app, alice).await[0].locked);
    assert_eq!(tick(&app, &clock, thu("21:45")).await.entries, NOTHING);
}

#[tokio::test]
async fn person_who_stops_a_zone_entry_is_not_asked_about_the_leave() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    // At 14:00 she switches to another project, still in the zone.
    db(&app, move |c| {
        start_timer(
            c,
            thu("14:00"),
            Actor::User(alice),
            1,
            alice,
            Some(kurs),
            "",
        )
        .unwrap();
        Ok(())
    })
    .await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    for now in ["14:05", "16:15", "21:00"] {
        assert_eq!(
            tick(&app, &clock, thu(now)).await.entries,
            NOTHING,
            "at {now}"
        );
    }
    let got = rows(&app, alice).await;
    assert_eq!(
        (
            got[0].start,
            got[0].end,
            got[0].status.as_str(),
            got[0].locked
        ),
        (thu("08:00"), Some(thu("14:00")), "ok", true)
    );
    assert_eq!((got[1].start, got[1].end), (thu("14:00"), None));
}

#[tokio::test]
async fn reconcile_is_idempotent() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    for (kind, at) in [
        (Kind::Enter, "08:00"),
        (Kind::Leave, "08:20"),
        (Kind::Enter, "08:24"),
        (Kind::Leave, "12:00"),
        (Kind::Enter, "12:30"),
    ] {
        ev(&app, &zone, kind, thu(at)).await;
    }
    let mut seen = Vec::new();
    // The last one is past midnight, where the open entry is closed.
    for now in [
        thu("08:30"),
        thu("12:05"),
        thu("12:40"),
        local("2026-12-11T01:00"),
    ] {
        let first = reconcile_at(&app, &zone, now).await;
        seen.push(first);
        assert_eq!(reconcile_at(&app, &zone, now).await, NOTHING, "at {now}");
    }
    assert_eq!(
        seen,
        vec![
            Report {
                created: 1,
                ..NOTHING
            },
            NOTHING,
            Report {
                updated: 1,
                created: 1,
                ..NOTHING
            },
            Report {
                updated: 1,
                ..NOTHING
            },
        ]
    );
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("12:00"))),
            review(thu("12:30"), Some(local("2026-12-11T00:00")), "auto_closed"),
        ]
    );
}

#[tokio::test]
async fn reconcile_never_overlaps_an_existing_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    // The person typed the day in the morning.
    let manual = db(&app, move |c| {
        let input = EntryInput {
            project_id: Some(praksis),
            description: String::new(),
            start: thu("08:00"),
            end: Some(thu("16:00")),
            tag_ids: Vec::new(),
        };
        Ok(entries::insert(
            c,
            thu("07:30"),
            Actor::User(alice),
            1,
            alice,
            &input,
            Source::Manual,
        )
        .unwrap())
    })
    .await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:05")).await;
    let report = tick(&app, &clock, thu("08:10")).await;
    assert_eq!(
        report.entries,
        Report {
            flagged: 1,
            ..NOTHING
        }
    );
    assert_eq!(
        spans(&app, alice).await,
        vec![review(
            thu("08:00"),
            Some(thu("16:00")),
            "possible_duplicate"
        )]
    );
    approve(&app, manual, thu("09:00")).await;
    ev(&app, &zone, Kind::Leave, thu("15:50")).await;
    for now in ["10:00", "16:10", "17:00"] {
        assert_eq!(
            tick(&app, &clock, thu(now)).await.entries,
            NOTHING,
            "at {now}"
        );
    }
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("08:00"), Some(thu("16:00")))]
    );
}

#[tokio::test]
async fn deleted_zone_entry_is_not_made_again() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    db(&app, move |c| {
        entries::delete(c, thu("08:10"), Actor::User(alice), 1, id).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(tick(&app, &clock, thu("08:15")).await.entries, NOTHING);
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    assert_eq!(tick(&app, &clock, thu("16:15")).await.entries, NOTHING);
    assert!(rows(&app, alice).await.is_empty());
    // A new stay is a new entry.
    ev(&app, &zone, Kind::Enter, thu("17:00")).await;
    assert_eq!(tick(&app, &clock, thu("17:05")).await.entries.created, 1);
}

#[tokio::test]
async fn entry_closed_at_midnight_and_the_next_one_touch() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("16:00")).await;
    tick(&app, &clock, thu("16:05")).await;
    let midnight = local("2026-12-11T00:00");
    ev(&app, &zone, Kind::Enter, midnight).await;
    let report = tick(&app, &clock, local("2026-12-11T00:05")).await;
    assert_eq!(
        report.entries,
        Report {
            created: 1,
            updated: 1,
            flagged: 0
        }
    );
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("16:00"), Some(midnight), "auto_closed"),
            ok(midnight, None),
        ]
    );
}

#[tokio::test]
async fn rule_change_rederives_only_inside_the_act_window() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    // A five-minute stay eight days ago and one today.
    let old = |hm: &str| local(&format!("2026-12-02T{hm}"));
    ev(&app, &zone, Kind::Enter, old("08:00")).await;
    ev(&app, &zone, Kind::Leave, old("08:05")).await;
    tick(&app, &clock, old("08:20")).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    ev(&app, &zone, Kind::Leave, thu("08:05")).await;
    tick(&app, &clock, thu("08:20")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(old("08:00"), Some(old("08:05"))),
            ok(thu("08:00"), Some(thu("08:05"))),
        ]
    );
    // Ten minutes' delay: under the new rules today's stay was a drive-by.
    let id = zone.id;
    db(&app, move |c| {
        let input = ZoneInput {
            project_id: Some(praksis),
            enter_delay_s: 600,
            ..ZoneInput::new("Workplace")
        };
        zones::update(c, thu("08:30"), Actor::User(alice), id, &input).unwrap();
        Ok(())
    })
    .await;
    let report = tick(&app, &clock, thu("08:35")).await;
    assert_eq!(
        report.entries,
        Report {
            flagged: 1,
            ..NOTHING
        }
    );
    // Today's entry is kept and marked; the one before the window is as it was.
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(old("08:00"), Some(old("08:05"))),
            review(thu("08:00"), Some(thu("08:05")), "late_event"),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("08:40")).await.entries, NOTHING);
    // A change that is not a rule (the name) is not news.
    let today = rows(&app, alice).await[1].id;
    approve(&app, today, thu("09:00")).await;
    db(&app, move |c| {
        let input = ZoneInput {
            project_id: Some(praksis),
            enter_delay_s: 600,
            ..ZoneInput::new("Workplace 2")
        };
        zones::update(c, thu("09:10"), Actor::User(alice), id, &input).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(tick(&app, &clock, thu("09:15")).await.entries, NOTHING);
}

#[tokio::test]
async fn deactivated_zone_closes_its_open_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = zone.id;
    let done = db(&app, move |c| {
        Ok(zones::delete(c, thu("10:00"), Actor::User(alice), id).unwrap())
    })
    .await;
    assert_eq!(done, Deleted::Deactivated);
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("10:00")), "auto_closed")]
    );
    let report = tick(&app, &clock, thu("10:05")).await;
    assert_eq!((report.zones, report.entries), (0, NOTHING));
    // Deleting it again changes nothing and writes no second row.
    let rows_before = for_subject_zone(&app, id).await;
    let again = db(&app, move |c| {
        Ok(zones::delete(c, thu("11:00"), Actor::User(alice), id).unwrap())
    })
    .await;
    assert_eq!(again, Deleted::Deactivated);
    assert_eq!(for_subject_zone(&app, id).await, rows_before);
}

async fn for_subject_zone(app: &App, id: i64) -> usize {
    db(app, move |c| for_subject(c, Subject::Zone(id)))
        .await
        .len()
}

#[tokio::test]
async fn unlinking_the_project_closes_the_open_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = zone.id;
    db(&app, move |c| {
        zones::update(
            c,
            thu("09:00"),
            Actor::User(alice),
            id,
            &ZoneInput::new("Workplace"),
        )
        .unwrap();
        Ok(())
    })
    .await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("09:00")), "auto_closed")]
    );
    assert_eq!(tick(&app, &clock, thu("09:05")).await.entries, NOTHING);
}

#[tokio::test]
async fn stop_by_another_person_is_always_a_stop_by_other() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "admin").await;
    db(&app, move |c| {
        start_timer(c, thu("08:00"), Actor::User(alice), 1, alice, None, "").unwrap();
        // Bob asks for a normal stop of alice's entry: it is still his stop.
        stop_timer(
            c,
            thu("09:00"),
            Actor::User(bob),
            1,
            alice,
            StopReason::Person,
        )
        .unwrap();
        Ok(())
    })
    .await;
    let got = rows(&app, alice).await;
    assert_eq!(got[0].end, Some(thu("09:00")));
    assert_eq!(got[0].reason.as_deref(), Some("stopped_by_other"));
    assert!(got[0].locked);
    // Her own stop is a normal one.
    db(&app, move |c| {
        start_timer(c, thu("10:00"), Actor::User(alice), 1, alice, None, "").unwrap();
        stop_timer(
            c,
            thu("11:00"),
            Actor::User(alice),
            1,
            alice,
            StopReason::Person,
        )
        .unwrap();
        Ok(())
    })
    .await;
    let got = rows(&app, alice).await;
    assert_eq!((got[1].status.as_str(), got[1].locked), ("ok", false));
}

#[tokio::test]
async fn ticker_closes_forgotten_timers() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    db(&app, move |c| {
        start_timer(c, thu("08:00"), Actor::User(alice), 1, alice, None, "").unwrap();
        Ok(())
    })
    .await;
    assert_eq!(tick(&app, &clock, thu("19:59")).await.timers_closed, 0);
    assert_eq!(tick(&app, &clock, thu("21:00")).await.timers_closed, 1);
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("20:00")), "auto_closed")]
    );
}

#[tokio::test]
async fn multi_day_stay_without_midnight_rule_never_duplicates_or_churns() {
    // A zone without the midnight rule and a person who stays four days,
    // with a one-minute GPS jump every half hour. Nine days later the
    // window's edge runs through the stay, and the machine's 12-hour entries
    // in the window change phase as `now` moves (`machine::LOOKBACK`). The
    // ticker runs every 17 minutes from the start of the stay to 13 days
    // after it.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(praksis),
            close_at_midnight: false,
            ..ZoneInput::new("Workplace")
        },
    )
    .await;
    let rules = zones::rules(&zone, oslo());
    let start = utc("2026-11-20T06:00:00Z");
    let half_hour = SignedDuration::from_mins(30);
    let mut log = vec![(start, Kind::Enter)];
    for k in 1..(4 * 48) {
        let at = start + half_hour * k;
        log.push((at, Kind::Leave));
        log.push((at + SignedDuration::from_mins(1), Kind::Enter));
    }
    log.push((start + SignedDuration::from_hours(96), Kind::Leave));

    let step = SignedDuration::from_mins(17);
    let last = start + SignedDuration::from_hours(13 * 24);
    let mut next_event = 0;
    let mut now = start;
    let mut ends: std::collections::HashMap<i64, Timestamp> = std::collections::HashMap::new();
    let mut drifted = 0;
    let mut stable_count = None;
    while now <= last {
        while next_event < log.len() && log[next_event].0 <= now {
            let (at, kind) = log[next_event];
            ev(&app, &zone, kind, at).await;
            next_event += 1;
        }
        tick(&app, &clock, now).await;
        let got = rows(&app, alice).await;
        for pair in got.windows(2) {
            let end = pair[0].end.expect("only the last entry runs");
            assert!(end <= pair[1].start, "overlap at {now}: {got:?}");
        }
        for r in &got {
            if let Some(end) = r.end {
                // A closed entry keeps its end.
                assert_eq!(*ends.entry(r.id).or_insert(end), end, "at {now}");
            }
        }
        if now > start + SignedDuration::from_hours(97) {
            // After the stay, no entry comes or goes.
            assert_eq!(
                *stable_count.get_or_insert(got.len()),
                got.len(),
                "at {now}"
            );
        }
        // Does the machine's answer in the window differ from the entries?
        let id = zone.id;
        let events = db(&app, move |c| zones::recorded_events(c, id, now - LOOKBACK)).await;
        let starts: Vec<Timestamp> = got.iter().map(|r| r.start).collect();
        if derive_window(&events, &rules, now)
            .iter()
            .any(|d| !starts.contains(&d.start))
        {
            drifted += 1;
        }
        now += step;
    }
    assert!(drifted > 10, "the window never drifted ({drifted})");
    // Each entry was marked at most once, and nothing is left to do.
    let flags = app
        .count(
            "SELECT COALESCE(MAX(n), 0) FROM (SELECT COUNT(*) AS n FROM audit_log
              WHERE subject_kind = 'entry' AND action = 'flag' GROUP BY subject_id)",
        )
        .await;
    assert!(flags <= 1, "an entry was flagged {flags} times");
    assert_eq!(reconcile_at(&app, &zone, last).await, NOTHING);
}

// Fix round 1: the review's probes and rulings.

fn fri(hm: &str) -> Timestamp {
    local(&format!("2026-12-11T{hm}"))
}

/// The person edits entry `id` at `at` through the model, as the edit page
/// does.
async fn edit(
    app: &App,
    user: i64,
    id: i64,
    at: Timestamp,
    f: impl FnOnce(&mut EntryInput) + Send + 'static,
) {
    db(app, move |c| {
        let e = entries::get(c, 1, id)?.unwrap();
        let mut input = EntryInput {
            project_id: e.project_id,
            description: e.description.clone(),
            start: e.start,
            end: e.end,
            tag_ids: entries::tag_ids(c, id)?,
        };
        f(&mut input);
        entries::update(c, at, Actor::User(user), 1, id, &input).unwrap();
        Ok(())
    })
    .await;
}

/// Sets the settings of zone `id` at `at`.
async fn set_zone(app: &App, user: i64, id: i64, at: Timestamp, input: ZoneInput) {
    db(app, move |c| {
        zones::update(c, at, Actor::User(user), id, &input).unwrap();
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn timer_stopped_inside_the_dwell_keeps_the_office_day() {
    for late_enter in [false, true] {
        let (app, clock) = app().await;
        let alice = add_user(&app, "alice", "editor").await;
        let office = project(&app, "Praksis").await;
        let home = project(&app, "Hjemmearbeid").await;
        db(&app, move |c| {
            start_timer(
                c,
                thu("07:00"),
                Actor::User(alice),
                1,
                alice,
                Some(home),
                "",
            )
            .unwrap();
            Ok(())
        })
        .await;
        let zone = work_zone(&app, alice, office).await;
        // At the office at 08:00; the home timer is stopped at 08:01, inside
        // the dwell (or before the enter even came in).
        if late_enter {
            late(&app, &zone, Kind::Enter, thu("08:00"), thu("08:30")).await;
        } else {
            ev(&app, &zone, Kind::Enter, thu("08:00")).await;
            tick(&app, &clock, thu("08:00:30")).await;
        }
        db(&app, move |c| {
            stop_timer(
                c,
                thu("08:01"),
                Actor::User(alice),
                1,
                alice,
                StopReason::Person,
            )
            .unwrap();
            Ok(())
        })
        .await;
        for now in ["08:30", "08:37", "12:00"] {
            tick(&app, &clock, thu(now)).await;
        }
        ev(&app, &zone, Kind::Leave, thu("16:00")).await;
        tick(&app, &clock, thu("16:30")).await;
        // The office day is there from where the timer ended; both are
        // marked.
        assert_eq!(
            spans(&app, alice).await,
            vec![
                review(thu("07:00"), Some(thu("08:01")), "possible_duplicate"),
                review(thu("08:01"), Some(thu("16:00")), "possible_duplicate"),
            ],
            "late enter: {late_enter}"
        );
        assert_eq!(tick(&app, &clock, thu("16:40")).await.entries, NOTHING);
    }
}

#[tokio::test]
async fn a_stay_inside_another_entry_is_refused_once() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    // The person typed the whole day under another project.
    let manual = db(&app, move |c| {
        let input = EntryInput {
            project_id: Some(kurs),
            description: String::new(),
            start: thu("07:00"),
            end: Some(thu("17:00")),
            tag_ids: Vec::new(),
        };
        Ok(entries::insert(
            c,
            thu("06:30"),
            Actor::User(alice),
            1,
            alice,
            &input,
            Source::Manual,
        )
        .unwrap())
    })
    .await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    // Ticks only after the day: the stay is wholly inside the typed entry.
    let report = tick(&app, &clock, thu("18:00")).await;
    assert_eq!(
        report.entries,
        Report {
            flagged: 1,
            ..NOTHING
        }
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_refusals").await, 1);
    approve(&app, manual, thu("18:05")).await;
    // Approved stays approved: the refusal is not news a second time, even
    // when the person writes the entry again.
    edit(&app, alice, manual, thu("18:10"), |i| {
        i.description = "Kurs hele dagen".into()
    })
    .await;
    assert_eq!(tick(&app, &clock, thu("18:15")).await.entries, NOTHING);
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("07:00"), Some(thu("17:00")))]
    );
}

#[tokio::test]
async fn editing_a_running_zone_entry_keeps_the_zone_in_charge() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    // A description is not a takeover.
    edit(&app, alice, id, thu("09:00"), |i| {
        i.description = "Avdeling 3".into()
    })
    .await;
    assert!(!rows(&app, alice).await[0].locked);
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    ev(&app, &zone, Kind::Enter, fri("08:00")).await;
    ev(&app, &zone, Kind::Leave, fri("16:00")).await;
    tick(&app, &clock, local("2026-12-12T12:00")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("16:00"))),
            ok(fri("08:00"), Some(fri("16:00"))),
        ]
    );
}

#[tokio::test]
async fn locked_running_zone_entry_is_closed_at_its_deadline() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    // The person gives it an end, then takes the end away again: it runs,
    // and it is theirs.
    edit(&app, alice, id, thu("09:00"), |i| {
        i.end = Some(thu("15:00"))
    })
    .await;
    edit(&app, alice, id, thu("09:05"), |i| i.end = None).await;
    let got = rows(&app, alice).await;
    assert_eq!((got[0].end, got[0].locked), (None, true));
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    // The leave contradicts the running entry: asked, not changed.
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), None, "late_event")]
    );
    // At its deadline (12 hours from its start) it is closed.
    assert_eq!(tick(&app, &clock, thu("19:55")).await.timers_closed, 0);
    assert_eq!(tick(&app, &clock, thu("20:00")).await.timers_closed, 1);
    // Friday is recorded; on Saturday nothing runs (52 hours on).
    ev(&app, &zone, Kind::Enter, fri("08:00")).await;
    tick(&app, &clock, fri("08:05")).await;
    tick(&app, &clock, local("2026-12-12T12:00")).await;
    let got = spans(&app, alice).await;
    assert_eq!(
        got[0],
        review(thu("08:00"), Some(thu("20:00")), "late_event")
    );
    assert_eq!(
        got[1],
        review(fri("08:00"), Some(fri("20:00")), "auto_closed")
    );
    assert_eq!(got.len(), 2);
}

#[tokio::test]
async fn a_break_in_a_zone_entry_leaves_the_end_to_the_zone() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    // Lunch, taken with Pause on the Today page.
    db(&app, move |c| {
        breaks::start_break(c, thu("12:00"), Actor::User(alice), 1, id).unwrap();
        breaks::end_break(c, thu("12:30"), Actor::User(alice), 1, id).unwrap();
        Ok(())
    })
    .await;
    assert!(!rows(&app, alice).await[0].locked);
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    for now in ["16:05", "16:15", "21:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("08:00"), Some(thu("16:00")))]
    );
    assert!(!rows(&app, alice).await[0].locked);
    let kept = db(&app, move |c| breaks::breaks_for(c, 1, id)).await;
    assert_eq!(kept.len(), 1);
    assert_eq!(
        (kept[0].start, kept[0].end),
        (Some(thu("12:00")), Some(thu("12:30")))
    );
}

#[tokio::test]
async fn linking_a_project_does_not_backfill_the_past_week() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let home = zone_with(&app, alice, ZoneInput::new("Hjemme")).await;
    for day in ["2026-12-07", "2026-12-08", "2026-12-09"] {
        ev(&app, &home, Kind::Enter, local(&format!("{day}T17:00"))).await;
        ev(&app, &home, Kind::Leave, local(&format!("{day}T23:00"))).await;
    }
    tick(&app, &clock, thu("08:00")).await;
    let hjemmearbeid = project(&app, "Hjemmearbeid").await;
    let input = ZoneInput {
        project_id: Some(hjemmearbeid),
        ..ZoneInput::new("Hjemme")
    };
    set_zone(&app, alice, home.id, thu("10:00"), input).await;
    assert_eq!(get(&app, home.id).await.unwrap().active_since, thu("10:00"));
    tick(&app, &clock, thu("10:01")).await;
    assert!(rows(&app, alice).await.is_empty());
    // From the link on, it works.
    ev(&app, &home, Kind::Enter, thu("17:00")).await;
    tick(&app, &clock, thu("17:05")).await;
    assert_eq!(spans(&app, alice).await, vec![ok(thu("17:00"), None)]);
}

#[tokio::test]
async fn switching_a_zone_back_on_keeps_the_entry_closed_at_deactivation() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let input = |active: bool| ZoneInput {
        project_id: Some(praksis),
        active,
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("10:00"), input(false)).await;
    set_zone(&app, alice, zone.id, thu("14:00"), input(true)).await;
    // The entry closed at 10:00 stays closed; the stay that goes on is
    // recorded from 14:00, marked.
    assert_eq!(tick(&app, &clock, thu("14:01")).await.entries.created, 1);
    tick(&app, &clock, thu("21:00")).await;
    assert_eq!(tick(&app, &clock, thu("21:01")).await.entries, NOTHING);
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("10:00")), "auto_closed"),
            review(thu("14:00"), Some(thu("20:00")), "late_event"),
        ]
    );
}

#[tokio::test]
async fn deleted_zone_entry_with_a_corrected_start_is_not_made_again() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let id = rows(&app, alice).await[0].id;
    edit(&app, alice, id, thu("17:00"), |i| i.start = thu("07:45")).await;
    assert_eq!(tick(&app, &clock, thu("17:01")).await.entries, NOTHING);
    db(&app, move |c| {
        entries::delete(c, thu("17:05"), Actor::User(alice), 1, id).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_tombstones").await, 1);
    assert_eq!(tick(&app, &clock, thu("17:10")).await.entries, NOTHING);
    assert!(rows(&app, alice).await.is_empty());
}

#[tokio::test]
async fn event_received_in_the_same_second_as_an_edit_is_news() {
    for received in ["21:10", "21:10:01"] {
        let (app, clock) = app().await;
        let alice = add_user(&app, "alice", "editor").await;
        let praksis = project(&app, "Praksis").await;
        let zone = work_zone(&app, alice, praksis).await;
        ev(&app, &zone, Kind::Enter, thu("08:00")).await;
        tick(&app, &clock, thu("21:00")).await;
        let id = rows(&app, alice).await[0].id;
        approve(&app, id, thu("21:05")).await;
        edit(&app, alice, id, thu("21:10"), |i| {
            i.end = Some(thu("16:30"))
        })
        .await;
        late(&app, &zone, Kind::Leave, thu("12:00"), thu(received)).await;
        late(&app, &zone, Kind::Enter, thu("12:30"), thu(received)).await;
        let report = tick(&app, &clock, thu("21:11")).await;
        assert_eq!(report.entries.flagged, 1, "received {received}");
    }
}

#[tokio::test]
async fn rule_change_that_changes_nothing_does_not_flag() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let id = rows(&app, alice).await[0].id;
    edit(&app, alice, id, thu("17:00"), |i| {
        i.end = Some(thu("16:30"))
    })
    .await;
    assert_eq!(tick(&app, &clock, thu("17:01")).await.entries, NOTHING);
    let input = ZoneInput {
        project_id: Some(praksis),
        leave_grace_s: 900,
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("18:00"), input).await;
    assert_eq!(tick(&app, &clock, thu("18:01")).await.entries, NOTHING);
    // One that does change it (three hours' delay: no entry) flags it.
    let input = ZoneInput {
        project_id: Some(praksis),
        enter_delay_s: 3600,
        leave_grace_s: 900,
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("18:10"), input).await;
    ev(&app, &zone, Kind::Leave, thu("08:30")).await;
    assert_eq!(tick(&app, &clock, thu("18:11")).await.entries.flagged, 1);
}

#[tokio::test]
async fn archived_project_only_logs() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, praksis).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    app.exec(format!(
        "UPDATE projects SET archived = 1 WHERE id = {praksis}"
    ))
    .await;
    tick(&app, &clock, thu("09:00")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    ev(&app, &zone, Kind::Enter, thu("17:00")).await;
    assert_eq!(tick(&app, &clock, thu("17:10")).await.entries, NOTHING);
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("09:00")), "auto_closed")]
    );
}

#[tokio::test]
async fn wake_reconciles_only_the_people_with_new_events() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let bob = add_user(&app, "bob", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let a = work_zone(&app, alice, praksis).await;
    let b = work_zone(&app, bob, praksis).await;
    ev(&app, &b, Kind::Enter, thu("08:00")).await;
    let seen = app.count("SELECT MAX(id) FROM zone_events").await;
    ev(&app, &a, Kind::Enter, thu("08:00")).await;
    clock.set(thu("08:05"));
    let (report, newest) = ticker::wake(&app.puffin, seen).await.unwrap();
    assert_eq!((report.zones, report.entries.created), (1, 1));
    assert_eq!(newest, seen + 1);
    assert_eq!(rows(&app, alice).await.len(), 1);
    assert!(rows(&app, bob).await.is_empty());
    // Nothing new: a wake does nothing; the full tick takes bob too.
    let (report, _) = ticker::wake(&app.puffin, newest).await.unwrap();
    assert_eq!(report.zones, 0);
    assert_eq!(tick(&app, &clock, thu("08:06")).await.entries.created, 1);
}

#[tokio::test]
async fn phase_gap_in_a_long_stay_is_marked_where_it_is() {
    // An open zone entry from another phase of the same stay (as the window
    // edge can give without the midnight rule): it closes at its own
    // deadline, and the rest of the stay becomes an entry marked for review.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(praksis),
            close_at_midnight: false,
            ..ZoneInput::new("Workplace")
        },
    )
    .await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    let z = zone.id;
    app.exec(format!(
        "INSERT INTO time_entries (org_id, user_id, project_id, start_at, source, zone_id,
                                   zone_start_at, created_at, updated_at)
         VALUES (1, {alice}, {praksis}, '2026-12-10T06:00:00Z', 'zone', {z},
                 '2026-12-10T06:00:00Z', '2026-12-10T06:00:00Z', '2026-12-10T06:00:00Z')"
    ))
    .await;
    tick(&app, &clock, thu("19:30")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("07:00"), Some(thu("19:00")), "auto_closed"),
            review(thu("19:00"), None, "possible_duplicate"),
        ]
    );
    tick(&app, &clock, thu("20:05")).await;
    assert_eq!(
        spans(&app, alice).await[1],
        review(thu("19:00"), Some(thu("20:00")), "possible_duplicate")
    );
    assert_eq!(tick(&app, &clock, thu("20:10")).await.entries, NOTHING);
}

// Fix round 2: the re-review's probes and rulings.

/// A local time on day `d` (`YYYY-MM-DD`).
fn on(d: &str, hm: &str) -> Timestamp {
    local(&format!("{d}T{hm}"))
}

/// A timer of `user` on `project` from `from`, stopped at `to`.
async fn timer(app: &App, user: i64, project: i64, from: Timestamp, to: Option<Timestamp>) {
    db(app, move |c| {
        start_timer(c, from, Actor::User(user), 1, user, Some(project), "").unwrap();
        if let Some(to) = to {
            stop_timer(c, to, Actor::User(user), 1, user, StopReason::Person).unwrap();
        }
        Ok(())
    })
    .await;
}

async fn set_archived(app: &App, project: i64, at: Timestamp, archived: bool) {
    db(app, move |c| {
        punctual_puffin::projects::set_archived(c, at, Actor::System, 1, project, archived)
            .unwrap();
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn late_stay_with_a_timer_at_its_tail_keeps_its_uncovered_hours() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, kurs, thu("15:00"), Some(thu("17:00"))).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("17:30")).await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("17:30")).await;
    let report = tick(&app, &clock, thu("17:31")).await;
    assert_eq!(
        report.entries,
        Report {
            created: 1,
            updated: 0,
            flagged: 1
        }
    );
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("15:00")), "possible_duplicate"),
            review(thu("15:00"), Some(thu("17:00")), "possible_duplicate"),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("18:31")).await.entries, NOTHING);
}

#[tokio::test]
async fn late_stay_with_a_timer_in_the_middle_keeps_the_morning() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, kurs, thu("12:00"), Some(thu("12:30"))).await;
    // A 30-second visit to the zone's area between two other entries is no
    // piece of its own.
    timer(&app, alice, kurs, thu("12:30:30"), Some(thu("13:00"))).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("16:30")).await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("16:30")).await;
    tick(&app, &clock, thu("16:31")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("12:00")), "possible_duplicate"),
            review(thu("12:00"), Some(thu("12:30")), "possible_duplicate"),
            review(thu("12:30:30"), Some(thu("13:00")), "possible_duplicate"),
            review(thu("13:00"), Some(thu("16:00")), "possible_duplicate"),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("17:31")).await.entries, NOTHING);
    // A leave even later in the day shortens only the last piece.
    late(&app, &zone, Kind::Leave, thu("14:00"), thu("18:00")).await;
    late(&app, &zone, Kind::Enter, thu("15:00"), thu("18:00")).await;
    tick(&app, &clock, thu("18:01")).await;
    let got = spans(&app, alice).await;
    assert_eq!(
        got[3],
        review(thu("13:00"), Some(thu("14:00")), "possible_duplicate")
    );
}

#[tokio::test]
async fn refusal_behind_an_entry_that_needs_a_look_is_recorded() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let home = project(&app, "Hjemmearbeid").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, home, thu("07:00"), None).await;
    tick(&app, &clock, thu("19:05")).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("20:00")).await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("20:00")).await;
    tick(&app, &clock, thu("20:01")).await;
    // The timer keeps its first reason; the refused stay is on record.
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("07:00"), Some(thu("19:00")), "auto_closed")]
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_refusals").await, 1);
}

#[tokio::test]
async fn deleted_stay_does_not_come_back_when_its_start_moves() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let id = rows(&app, alice).await[0].id;
    db(&app, move |c| {
        entries::delete(c, thu("17:00"), Actor::User(alice), 1, id).unwrap();
        Ok(())
    })
    .await;
    // An earlier visit comes in late: the stay now starts at 07:30.
    late(&app, &zone, Kind::Enter, thu("07:30"), thu("18:00")).await;
    late(&app, &zone, Kind::Leave, thu("07:55"), thu("18:00")).await;
    tick(&app, &clock, thu("18:01")).await;
    // Only the new hours before the deleted ones are made, marked; the
    // deleted 08:00-16:00 stays deleted.
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("07:30"), Some(thu("08:00")), "late_event")]
    );
    assert_eq!(tick(&app, &clock, thu("18:02")).await.entries, NOTHING);
}

async fn home_week(app: &App, zone: &Zone) {
    for d in ["2026-12-07", "2026-12-08", "2026-12-09"] {
        ev(app, zone, Kind::Enter, on(d, "17:00")).await;
        ev(app, zone, Kind::Leave, on(d, "23:00")).await;
    }
}

#[tokio::test]
async fn unarchiving_the_project_does_not_backfill_the_week() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let hjem = project(&app, "Hjemmearbeid").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(hjem),
            ..ZoneInput::new("Hjemme")
        },
    )
    .await;
    set_archived(&app, hjem, on("2026-12-07", "09:00"), true).await;
    home_week(&app, &zone).await;
    tick(&app, &clock, thu("08:00")).await;
    set_archived(&app, hjem, thu("10:00"), false).await;
    assert_eq!(get(&app, zone.id).await.unwrap().active_since, thu("10:00"));
    tick(&app, &clock, thu("10:01")).await;
    assert!(rows(&app, alice).await.is_empty());
}

#[tokio::test]
async fn unarchiving_keeps_the_entry_closed_at_archiving() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    set_archived(&app, office, thu("10:00"), true).await;
    tick(&app, &clock, thu("10:00:30")).await;
    set_archived(&app, office, thu("14:00"), false).await;
    tick(&app, &clock, thu("14:01")).await;
    ev(&app, &zone, Kind::Leave, thu("17:00")).await;
    tick(&app, &clock, thu("21:00")).await;
    // Closed at archiving and never reopened; the stay that went on is
    // recorded from the unarchiving, marked.
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("10:00:30")), "auto_closed"),
            review(thu("14:00"), Some(thu("17:00")), "late_event"),
        ]
    );
}

#[tokio::test]
async fn moving_from_an_archived_project_does_not_backfill() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let old = project(&app, "Gammel").await;
    let new = project(&app, "Ny").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(old),
            ..ZoneInput::new("Hjemme")
        },
    )
    .await;
    set_archived(&app, old, on("2026-12-07", "09:00"), true).await;
    home_week(&app, &zone).await;
    tick(&app, &clock, thu("08:00")).await;
    let input = ZoneInput {
        project_id: Some(new),
        ..ZoneInput::new("Hjemme")
    };
    set_zone(&app, alice, zone.id, thu("10:00"), input).await;
    tick(&app, &clock, thu("10:01")).await;
    assert!(rows(&app, alice).await.is_empty());
}

#[tokio::test]
async fn stay_going_on_after_a_relink_is_recorded_from_the_link() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    set_zone(
        &app,
        alice,
        zone.id,
        thu("10:00"),
        ZoneInput::new("Workplace"),
    )
    .await;
    tick(&app, &clock, thu("10:01")).await;
    let linked = ZoneInput {
        project_id: Some(office),
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("14:00"), linked).await;
    for now in ["14:01", "15:00", "16:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    ev(&app, &zone, Kind::Leave, thu("17:00")).await;
    tick(&app, &clock, thu("17:15")).await;
    tick(&app, &clock, thu("21:00")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("08:00"), Some(thu("10:00")), "auto_closed"),
            review(thu("14:00"), Some(thu("17:00")), "late_event"),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("21:01")).await.entries, NOTHING);
}

#[tokio::test]
async fn start_edit_of_a_running_zone_entry_keeps_the_zone_end() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    edit(&app, alice, id, thu("09:00"), |i| i.start = thu("07:45")).await;
    assert!(!rows(&app, alice).await[0].locked);
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    for now in ["16:01", "16:15", "22:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("07:45"), Some(thu("16:00")))]
    );
    // Once closed, a new start is the person's.
    edit(&app, alice, id, thu("22:10"), |i| i.start = thu("07:50")).await;
    assert!(rows(&app, alice).await[0].locked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_of_wakes_does_not_starve_the_full_tick() {
    let (app, clock) = app().await;
    let carol = add_user(&app, "carol", "editor").await;
    let office = project(&app, "Praksis").await;
    timer(&app, carol, office, thu("06:00"), None).await;
    let handle = ticker::spawn_every(app.puffin.clone(), std::time::Duration::from_millis(500));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // The timer is now past its 12 hours; wakes come every 100 ms.
    clock.set(thu("19:00"));
    for _ in 0..25 {
        app.puffin.zone_wake.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let open = rows(&app, carol).await[0].end.is_none();
    handle.abort();
    assert!(!open, "the wakes held up the full tick");
}

// Fix round 3: the second re-review's probes and rulings.

fn zone_cover(rows: &[Row], from: Timestamp, to: Timestamp) -> i64 {
    rows.iter()
        .filter(|r| r.source == "zone")
        .map(|r| {
            let s = r.start.max(from);
            let e = r.end.unwrap_or(to).min(to);
            if e > s {
                e.as_second() - s.as_second()
            } else {
                0
            }
        })
        .sum()
}

async fn break_button(app: &App, user: i64, at: Timestamp, button: breaks::BreakButton) -> bool {
    db(app, move |c| {
        Ok(breaks::break_button(c, at, Actor::User(user), 1, user, button).unwrap())
    })
    .await
}

#[tokio::test]
async fn lunch_out_of_the_zone_during_a_pause_books_no_break_over_work() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    // Pause at 12:00, out for lunch 12:05-12:45 (past the grace).
    assert!(break_button(&app, alice, thu("12:00"), breaks::BreakButton::Start).await);
    ev(&app, &zone, Kind::Leave, thu("12:05")).await;
    tick(&app, &clock, thu("12:20")).await;
    ev(&app, &zone, Kind::Enter, thu("12:45")).await;
    tick(&app, &clock, thu("12:49")).await;
    // Resume on the page from before lunch: the new entry has no break to
    // end, so nothing happens.
    assert!(!break_button(&app, alice, thu("12:50"), breaks::BreakButton::End).await);
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let got = rows(&app, alice).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("12:05"))),
            ok(thu("12:45"), Some(thu("16:00"))),
        ]
    );
    let afternoon = got[1].id;
    assert!(
        db(&app, move |c| breaks::breaks_for(c, 1, afternoon))
            .await
            .is_empty()
    );
    // A Pause while a break is open does nothing either.
    db(&app, move |c| {
        start_timer(c, thu("17:00"), Actor::User(alice), 1, alice, None, "").unwrap();
        Ok(())
    })
    .await;
    assert!(break_button(&app, alice, thu("17:10"), breaks::BreakButton::Start).await);
    assert!(!break_button(&app, alice, thu("17:20"), breaks::BreakButton::Start).await);
}

#[tokio::test]
async fn a_lunch_timer_hands_the_stay_back_to_the_zone() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    timer(&app, alice, kurs, thu("12:00"), None).await;
    assert_eq!(tick(&app, &clock, thu("12:15")).await.entries, NOTHING);
    db(&app, move |c| {
        stop_timer(
            c,
            thu("12:30"),
            Actor::User(alice),
            1,
            alice,
            StopReason::Person,
        )
        .unwrap();
        Ok(())
    })
    .await;
    for now in ["12:31", "14:00", "15:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    tick(&app, &clock, thu("23:00")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("12:00"))),
            ok(thu("12:00"), Some(thu("12:30"))),
            ok(thu("12:30"), Some(thu("16:00"))),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("23:01")).await.entries, NOTHING);
}

#[tokio::test]
async fn a_stay_cut_back_and_grown_again_gets_its_pieces_back() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, kurs, thu("10:00"), Some(thu("11:00"))).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("11:30")).await;
    tick(&app, &clock, thu("11:31")).await;
    let p2 = rows(&app, alice).await[2].id;
    db(&app, move |c| {
        breaks::add_break(
            c,
            thu("13:00"),
            Actor::User(alice),
            1,
            p2,
            punctual_puffin::period::BreakSpan::Range(thu("12:00"), thu("12:30")),
        )
        .unwrap();
        Ok(())
    })
    .await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    // A late leave at 09:00: the stay is 08:00-09:00, the second piece goes
    // (its break is kept in the audit row).
    late(&app, &zone, Kind::Leave, thu("09:00"), thu("17:00")).await;
    tick(&app, &clock, thu("17:01")).await;
    assert!(rows(&app, alice).await.iter().all(|r| r.id != p2));
    let discard: String = db(&app, move |c| {
        c.query_row(
            "SELECT before_json FROM audit_log
              WHERE subject_kind = 'entry' AND subject_id = ?1 AND action = 'discard'",
            [p2],
            |r| r.get(0),
        )
    })
    .await;
    // The break 12:00-12:30 local (11:00Z) is in the row.
    assert!(discard.contains("2026-12-10T11:00:00Z"), "{discard}");
    // The re-enter at 09:05 comes in: the stay is 08:00-16:00 again.
    late(&app, &zone, Kind::Enter, thu("09:05"), thu("17:30")).await;
    tick(&app, &clock, thu("17:31")).await;
    let got = rows(&app, alice).await;
    assert_eq!(zone_cover(&got, thu("08:00"), thu("16:00")), 7 * 3600);
    assert_eq!(tick(&app, &clock, thu("18:00")).await.entries, NOTHING);
}

#[tokio::test]
async fn an_entry_the_person_edited_is_never_discarded() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let id = rows(&app, alice).await[0].id;
    edit(&app, alice, id, thu("09:30"), |i| {
        i.start = thu("09:00");
        i.description = "fra 09".into();
    })
    .await;
    late(&app, &zone, Kind::Leave, thu("08:20"), thu("10:00")).await;
    late(&app, &zone, Kind::Enter, thu("08:40"), thu("10:00")).await;
    tick(&app, &clock, thu("10:01")).await;
    let got = rows(&app, alice).await;
    let kept = got
        .iter()
        .find(|r| r.id == id)
        .expect("the edited entry was removed");
    assert_eq!(kept.status, "needs_review");
    // It is closed when the stay that has the person inside ends.
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let got = rows(&app, alice).await;
    let kept = got.iter().find(|r| r.id == id).unwrap();
    assert_eq!(kept.end, Some(thu("16:00")));
    assert_eq!(tick(&app, &clock, thu("16:30")).await.entries, NOTHING);
}

#[tokio::test]
async fn an_earlier_piece_does_not_grow_over_deleted_hours() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, kurs, thu("10:00"), Some(thu("11:00"))).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("16:30")).await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("16:30")).await;
    tick(&app, &clock, thu("16:31")).await;
    let all = rows(&app, alice).await;
    let p2 = all.iter().rfind(|r| r.source == "zone").unwrap().id;
    let t = all.iter().find(|r| r.source == "timer").unwrap().id;
    for (id, at) in [(p2, "17:00"), (t, "17:01")] {
        db(&app, move |c| {
            entries::delete(c, thu(at), Actor::User(alice), 1, id).unwrap();
            Ok(())
        })
        .await;
    }
    tick(&app, &clock, thu("17:05")).await;
    let got = rows(&app, alice).await;
    assert_eq!(zone_cover(&got, thu("11:00"), thu("16:00")), 0);
    // The hours the timer had (not deleted zone hours) are the zone's again.
    assert_eq!(zone_cover(&got, thu("08:00"), thu("11:00")), 3 * 3600);
    assert_eq!(tick(&app, &clock, thu("17:10")).await.entries, NOTHING);
}

#[tokio::test]
async fn a_deleted_morning_does_not_hide_the_afternoon_after_a_relink() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    set_zone(
        &app,
        alice,
        zone.id,
        thu("10:00"),
        ZoneInput::new("Workplace"),
    )
    .await;
    let id = rows(&app, alice).await[0].id;
    db(&app, move |c| {
        entries::delete(c, thu("10:30"), Actor::User(alice), 1, id).unwrap();
        Ok(())
    })
    .await;
    let linked = ZoneInput {
        project_id: Some(office),
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("14:00"), linked).await;
    tick(&app, &clock, thu("14:01")).await;
    ev(&app, &zone, Kind::Leave, thu("17:00")).await;
    tick(&app, &clock, thu("17:15")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("14:00"), Some(thu("17:00")), "late_event")]
    );
}

#[tokio::test]
async fn a_project_change_mid_stay_splits_the_entry() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let a = project(&app, "A").await;
    let b = project(&app, "B").await;
    let zone = work_zone(&app, alice, a).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let moved = ZoneInput {
        project_id: Some(b),
        ..ZoneInput::new("Workplace")
    };
    set_zone(&app, alice, zone.id, thu("10:00"), moved).await;
    for now in ["10:01", "12:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let got = rows(&app, alice).await;
    assert_eq!(
        got.iter()
            .map(|r| (r.start, r.end, r.project_id))
            .collect::<Vec<_>>(),
        vec![
            (thu("08:00"), Some(thu("10:00")), Some(a)),
            (thu("10:00"), Some(thu("16:00")), Some(b)),
        ]
    );
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_refusals").await, 0);
}

#[tokio::test]
async fn no_entry_starts_after_now() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    // Saved at 10:00 by a clock that then stepped back to 09:00.
    let id = db(&app, move |c| {
        let input = ZoneInput {
            project_id: Some(office),
            ..ZoneInput::new("Workplace")
        };
        Ok(zones::insert(c, thu("10:00"), Actor::User(alice), alice, &input).unwrap())
    })
    .await;
    let zone = get(&app, id).await.unwrap();
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("09:00")).await;
    assert!(
        rows(&app, alice)
            .await
            .iter()
            .all(|r| r.start <= thu("09:00"))
    );
}

#[tokio::test]
async fn unarchiving_is_in_the_zone_log() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    set_archived(&app, office, thu("09:00"), true).await;
    set_archived(&app, office, thu("10:00"), false).await;
    let id = zone.id;
    let log = db(&app, move |c| for_subject(c, Subject::Zone(id))).await;
    let last = log.last().unwrap();
    assert_eq!(last.action, "project_unarchived");
    assert_eq!(last.at, thu("10:00"));
}

/// The person's own entry of `source` from `from` to `to`, saved at `now`.
#[allow(clippy::too_many_arguments)]
async fn own_entry(
    app: &App,
    actor: Actor,
    user: i64,
    project: i64,
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
    source: Source,
) -> i64 {
    db(app, move |c| {
        let input = EntryInput {
            project_id: Some(project),
            description: String::new(),
            start: from,
            end: Some(to),
            tag_ids: vec![],
        };
        Ok(entries::insert(c, now, actor, 1, user, &input, source).unwrap())
    })
    .await
}

/// Pairs of the person's entries that overlap, a running one counted up to
/// `now`.
fn overlapping_rows(rows: &[Row], now: Timestamp) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for (i, x) in rows.iter().enumerate() {
        for y in &rows[i + 1..] {
            if y.start < x.end.unwrap_or(now) && x.start < y.end.unwrap_or(now) {
                out.push((x.id, y.id));
            }
        }
    }
    out
}

#[tokio::test]
async fn an_entry_typed_ahead_does_not_end_the_running_zone_entry_early() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    // Typed in the morning for the afternoon.
    own_entry(
        &app,
        Actor::User(alice),
        alice,
        kurs,
        thu("15:00"),
        thu("16:00"),
        thu("07:00"),
        Source::Manual,
    )
    .await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("08:00"), None), ok(thu("15:00"), Some(thu("16:00")))]
    );
    // A timer started later takes over and the zone resumes after it,
    // still running: nothing overlaps.
    timer(&app, alice, kurs, thu("09:00"), Some(thu("10:00"))).await;
    tick(&app, &clock, thu("10:05")).await;
    let got = rows(&app, alice).await;
    assert!(overlapping_rows(&got, thu("10:05")).is_empty(), "{got:#?}");
    assert_eq!(tick(&app, &clock, thu("12:00")).await.entries, NOTHING);
    // Once the typed entry has begun, the running zone entry ends there,
    // with no flag.
    tick(&app, &clock, thu("15:01")).await;
    let got = rows(&app, alice).await;
    assert!(overlapping_rows(&got, thu("15:01")).is_empty(), "{got:#?}");
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("09:00"))),
            ok(thu("09:00"), Some(thu("10:00"))),
            ok(thu("10:00"), Some(thu("15:00"))),
            ok(thu("15:00"), Some(thu("16:00"))),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("15:30")).await.entries, NOTHING);
    ev(&app, &zone, Kind::Leave, thu("17:00")).await;
    tick(&app, &clock, thu("17:15")).await;
    let got = rows(&app, alice).await;
    assert!(overlapping_rows(&got, thu("17:15")).is_empty(), "{got:#?}");
    assert_eq!(tick(&app, &clock, thu("17:16")).await.entries, NOTHING);
}

#[tokio::test]
async fn a_stop_or_typed_end_then_an_entry_in_the_same_second_is_not_a_takeover() {
    for how in [
        "stop then manual",
        "typed end then manual",
        "stop then workout",
    ] {
        let (app, clock) = app().await;
        let alice = add_user(&app, "alice", "editor").await;
        let office = project(&app, "Praksis").await;
        let kurs = project(&app, "Kurs").await;
        let zone = work_zone(&app, alice, office).await;
        ev(&app, &zone, Kind::Enter, thu("08:00")).await;
        tick(&app, &clock, thu("08:03")).await;
        let id = rows(&app, alice).await[0].id;
        if how.starts_with("stop") {
            db(&app, move |c| {
                stop_timer(
                    c,
                    thu("12:00"),
                    Actor::User(alice),
                    1,
                    alice,
                    StopReason::Person,
                )
                .unwrap();
                Ok(())
            })
            .await;
        } else {
            edit(&app, alice, id, thu("12:05"), |i| {
                i.end = Some(thu("12:00"))
            })
            .await;
        }
        tick(&app, &clock, thu("12:15")).await;
        let (actor, source) = if how.ends_with("workout") {
            (Actor::System, Source::Workout)
        } else {
            (Actor::User(alice), Source::Manual)
        };
        own_entry(
            &app,
            actor,
            alice,
            kurs,
            thu("12:00"),
            thu("13:00"),
            thu("13:30"),
            source,
        )
        .await;
        for now in ["13:31", "14:00", "15:00"] {
            tick(&app, &clock, thu(now)).await;
        }
        ev(&app, &zone, Kind::Leave, thu("16:00")).await;
        tick(&app, &clock, thu("16:15")).await;
        let got = rows(&app, alice).await;
        // The person's end stays: the zone makes nothing after it.
        assert_eq!(
            zone_cover(&got, thu("12:00"), thu("16:00")),
            0,
            "{how}: {got:#?}"
        );
        assert_eq!(got.len(), 2, "{how}: {got:#?}");
    }
}

#[tokio::test]
async fn a_takeover_is_recorded_when_the_timer_starts_and_survives_a_corrected_start() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    let piece = rows(&app, alice).await[0].id;
    timer(&app, alice, kurs, thu("12:00"), None).await;
    let t = rows(&app, alice)
        .await
        .into_iter()
        .find(|r| r.source == "timer")
        .unwrap()
        .id;
    let by: Option<i64> = db(&app, move |c| {
        c.query_row(
            "SELECT taken_over_by FROM time_entries WHERE id = ?1",
            [piece],
            |r| r.get(0),
        )
    })
    .await;
    assert_eq!(by, Some(t));
    // The person corrects the lunch timer's start: still a takeover.
    edit(&app, alice, t, thu("12:10"), |i| i.start = thu("12:05")).await;
    assert_eq!(tick(&app, &clock, thu("12:15")).await.entries, NOTHING);
    db(&app, move |c| {
        stop_timer(
            c,
            thu("12:30"),
            Actor::User(alice),
            1,
            alice,
            StopReason::Person,
        )
        .unwrap();
        Ok(())
    })
    .await;
    for now in ["12:31", "14:00", "15:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            ok(thu("08:00"), Some(thu("12:00"))),
            ok(thu("12:05"), Some(thu("12:30"))),
            ok(thu("12:30"), Some(thu("16:00"))),
        ]
    );
    assert_eq!(tick(&app, &clock, thu("16:16")).await.entries, NOTHING);
}

#[tokio::test]
async fn a_room_zone_inside_a_building_zone_hands_the_stay_back() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let building = work_zone(&app, alice, office).await;
    let room = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(kurs),
            ..ZoneInput::new("Room")
        },
    )
    .await;
    ev(&app, &building, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:03")).await;
    ev(&app, &room, Kind::Enter, thu("12:00")).await;
    tick(&app, &clock, thu("12:04")).await;
    ev(&app, &room, Kind::Leave, thu("13:00")).await;
    for now in ["13:11", "14:00", "15:00"] {
        tick(&app, &clock, thu(now)).await;
    }
    ev(&app, &building, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    let got = rows(&app, alice).await;
    assert!(overlapping_rows(&got, thu("16:15")).is_empty(), "{got:#?}");
    assert!(
        zone_cover(&got, thu("13:00"), thu("16:00")) >= 2 * 3600 + 3000,
        "{got:#?}"
    );
}

#[tokio::test]
async fn a_later_delete_does_not_widen_an_earlier_one() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let kurs = project(&app, "Kurs").await;
    let zone = work_zone(&app, alice, office).await;
    timer(&app, alice, kurs, thu("09:00"), Some(thu("09:30"))).await;
    late(&app, &zone, Kind::Enter, thu("08:00"), thu("09:45")).await;
    tick(&app, &clock, thu("09:46")).await;
    let pieces: Vec<Row> = rows(&app, alice)
        .await
        .into_iter()
        .filter(|r| r.source == "zone")
        .collect();
    assert_eq!(pieces.len(), 2, "{pieces:#?}");
    // The running piece is deleted at 10:00 (the rest of that stay is the
    // person's), the earlier piece much later.
    let (first, running) = (pieces[0].id, pieces[1].id);
    db(&app, move |c| {
        entries::delete(c, thu("10:00"), Actor::User(alice), 1, running).unwrap();
        Ok(())
    })
    .await;
    ev(&app, &zone, Kind::Leave, thu("10:05")).await;
    tick(&app, &clock, thu("10:20")).await;
    db(&app, move |c| {
        entries::delete(c, thu("17:00"), Actor::User(alice), 1, first).unwrap();
        Ok(())
    })
    .await;
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_tombstones").await, 2);
    // A later stay delivered late is made: the first delete still blocks
    // only up to 10:00 for other stays.
    late(&app, &zone, Kind::Enter, thu("11:00"), thu("17:30")).await;
    late(&app, &zone, Kind::Leave, thu("16:00"), thu("17:30")).await;
    tick(&app, &clock, thu("17:31")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![
            review(thu("09:00"), Some(thu("09:30")), "possible_duplicate"),
            ok(thu("11:00"), Some(thu("16:00"))),
        ]
    );
}

/// A zone of `user` on `project` with the standard rules, made at `at`
/// (it makes entries from then on).
async fn zone_made_at(app: &App, user: i64, project: i64, at: Timestamp) -> Zone {
    let id = db(app, move |c| {
        Ok(zones::insert(
            c,
            at,
            Actor::User(user),
            user,
            &ZoneInput {
                project_id: Some(project),
                ..ZoneInput::new("Workplace")
            },
        )
        .unwrap())
    })
    .await;
    get(app, id).await.unwrap()
}

/// The `discard` audit rows of the person's entries.
async fn discards(app: &App) -> i64 {
    app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry' AND action = 'discard'")
        .await
}

#[tokio::test]
async fn a_blip_before_the_zone_was_made_leaves_no_entry() {
    // Found live: the zone is made at 10:00. An enter at 09:52 comes in,
    // and the stay that went on at 10:00 is made from then (marked). Then
    // the leave of the same second comes in: the two cancel out, so the
    // stay never was, and the entry made from 10:00 must go.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = zone_made_at(&app, alice, office, thu("10:00")).await;
    late(&app, &zone, Kind::Enter, thu("09:52"), thu("10:01")).await;
    tick(&app, &clock, thu("10:01")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("10:00"), None, "late_event")]
    );
    late(&app, &zone, Kind::Leave, thu("09:52"), thu("10:02")).await;
    let report = tick(&app, &clock, thu("10:02")).await;
    assert_eq!(report.entries.updated, 1);
    assert!(rows(&app, alice).await.is_empty());
    assert_eq!(discards(&app).await, 1);
    // Nothing comes back, and nothing more happens.
    assert_eq!(tick(&app, &clock, thu("12:00")).await.entries, NOTHING);
    assert!(rows(&app, alice).await.is_empty());
}

#[tokio::test]
async fn a_blip_in_a_stay_that_vanished_later_leaves_no_entry() {
    // The same, with the zone made long before: the blip's enter comes in
    // alone (the leave is late), the entry runs, then the leave cancels it.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:05")).await;
    assert_eq!(spans(&app, alice).await, vec![ok(thu("08:00"), None)]);
    late(&app, &zone, Kind::Leave, thu("08:00"), thu("08:10")).await;
    tick(&app, &clock, thu("08:10")).await;
    assert!(rows(&app, alice).await.is_empty());
    assert_eq!(discards(&app).await, 1);
    // A real stay later in the day is made as usual.
    ev(&app, &zone, Kind::Enter, thu("09:00")).await;
    tick(&app, &clock, thu("09:05")).await;
    assert_eq!(spans(&app, alice).await, vec![ok(thu("09:00"), None)]);
}

#[tokio::test]
async fn an_orphan_entry_the_person_touched_is_kept() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = zone_made_at(&app, alice, office, thu("10:00")).await;
    late(&app, &zone, Kind::Enter, thu("09:52"), thu("10:01")).await;
    tick(&app, &clock, thu("10:01")).await;
    let id = rows(&app, alice).await[0].id;
    db(&app, move |c| {
        punctual_puffin::review::approve(
            c,
            thu("10:01:30"),
            Actor::User(alice),
            1,
            Subject::Entry(id),
        )
        .unwrap();
        Ok(())
    })
    .await;
    late(&app, &zone, Kind::Leave, thu("09:52"), thu("10:02")).await;
    tick(&app, &clock, thu("10:02")).await;
    assert_eq!(rows(&app, alice).await.len(), 1);
    assert_eq!(discards(&app).await, 0);
}

#[tokio::test]
async fn a_stay_from_before_the_zone_was_made_ends_at_the_leave() {
    // The enter came before the zone was made, the leave after: the entry
    // runs from when the zone was made to the leave, and stays marked.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = zone_made_at(&app, alice, office, thu("10:00")).await;
    late(&app, &zone, Kind::Enter, thu("09:52"), thu("10:01")).await;
    tick(&app, &clock, thu("10:01")).await;
    ev(&app, &zone, Kind::Leave, thu("10:20")).await;
    tick(&app, &clock, thu("10:25")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("10:00"), None, "late_event")]
    );
    tick(&app, &clock, thu("10:31")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("10:00"), Some(thu("10:20")), "late_event")]
    );
    assert_eq!(discards(&app).await, 0);
    assert_eq!(tick(&app, &clock, thu("12:00")).await.entries, NOTHING);
    // Both events in one go give the same.
    let bob = add_user(&app, "bob", "editor").await;
    let zone = zone_made_at(&app, bob, office, thu("10:00")).await;
    late(&app, &zone, Kind::Enter, thu("09:52"), thu("12:00")).await;
    late(&app, &zone, Kind::Leave, thu("10:20"), thu("12:00")).await;
    tick(&app, &clock, thu("12:01")).await;
    assert_eq!(
        spans(&app, bob).await,
        vec![review(thu("10:00"), Some(thu("10:20")), "late_event")]
    );
}

#[tokio::test]
async fn a_late_blip_leave_after_a_whole_day_keeps_the_day() {
    // Review probe P2: the enter at 08:00 and the leave at 16:00 make the
    // day. Then a leave stamped 08:00 comes in late: with the enter it is a
    // blip, so the log no longer has the stay. The recorded leave at 16:00
    // still says the person was inside: the day is kept and marked.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:05")).await;
    ev(&app, &zone, Kind::Leave, thu("16:00")).await;
    tick(&app, &clock, thu("16:15")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![ok(thu("08:00"), Some(thu("16:00")))]
    );
    late(&app, &zone, Kind::Leave, thu("08:00"), thu("16:30")).await;
    tick(&app, &clock, thu("16:30")).await;
    assert_eq!(
        spans(&app, alice).await,
        vec![review(thu("08:00"), Some(thu("16:00")), "late_event")]
    );
    assert_eq!(discards(&app).await, 0);
    assert_eq!(tick(&app, &clock, thu("17:00")).await.entries, NOTHING);
}

#[tokio::test]
async fn an_orphan_entry_with_the_persons_break_is_kept() {
    // Review probe P3: Pause and Resume on the entry count as touching it.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = work_zone(&app, alice, office).await;
    ev(&app, &zone, Kind::Enter, thu("08:00")).await;
    tick(&app, &clock, thu("08:05")).await;
    db(&app, move |c| {
        for (at, button) in [
            (thu("08:06"), breaks::BreakButton::Start),
            (thu("08:08"), breaks::BreakButton::End),
        ] {
            breaks::break_button(c, at, Actor::User(alice), 1, alice, button).unwrap();
        }
        Ok(())
    })
    .await;
    late(&app, &zone, Kind::Leave, thu("08:00"), thu("08:10")).await;
    tick(&app, &clock, thu("08:10")).await;
    assert_eq!(rows(&app, alice).await.len(), 1);
    assert_eq!(discards(&app).await, 0);
}

#[tokio::test]
async fn a_long_stay_cut_by_its_own_entries_records_no_refusal() {
    // Review probe P6: a zone without the midnight rule and a person inside
    // for twelve days with flaps every few hours. The window's phase shifts
    // overlap only the zone's own entries: the stay is recorded by them, so
    // nothing is refused, nothing needs a look as "not recorded", and
    // nothing is removed.
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let office = project(&app, "Praksis").await;
    let zone = zone_with(
        &app,
        alice,
        ZoneInput {
            project_id: Some(office),
            close_at_midnight: false,
            ..ZoneInput::new("Site")
        },
    )
    .await;
    let start = utc("2026-11-20T06:00:00Z");
    ev(&app, &zone, Kind::Enter, start).await;
    let mut t = start;
    let mut k = 0i64;
    let end = start + SignedDuration::from_hours(24 * 12);
    let mut next_flap = start + SignedDuration::from_secs(3 * 3600 + 17 * 60);
    while t < end {
        if t >= next_flap {
            ev(&app, &zone, Kind::Leave, next_flap).await;
            ev(
                &app,
                &zone,
                Kind::Enter,
                next_flap + SignedDuration::from_secs(120),
            )
            .await;
            k += 1;
            next_flap += SignedDuration::from_secs(2 * 3600 + (k * 2311) % 7200);
        }
        tick(&app, &clock, t).await;
        t += SignedDuration::from_secs(1800);
    }
    assert_eq!(app.count("SELECT COUNT(*) FROM zone_refusals").await, 0);
    let pending = db(&app, move |c| punctual_puffin::review::pending(c, 1, alice)).await;
    assert!(
        pending
            .iter()
            .all(|i| !matches!(i.subject, Subject::ZoneRefusal(_))),
        "{pending:?}"
    );
    assert_eq!(discards(&app).await, 0);
}

// ---------------------------------------------------------------------------
// Several organisations: the zone, the key and the ticker follow the person
// ---------------------------------------------------------------------------

/// alice in organisation 1, bob in a second one with its own project "Kurs";
/// the ids of bob, his organisation and the project.
async fn bob_in_his_own_org(app: &App) -> (i64, i64, i64) {
    let bob = add_user(app, "bob", "editor").await;
    let second = add_org(app, "Andre").await;
    put_in_org(app, bob, second, false).await;
    let kurs = db(app, move |c| {
        c.execute(
            "INSERT INTO projects (org_id, name) VALUES (?1, 'Kurs')",
            params![second],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await;
    (bob, second, kurs)
}

#[tokio::test]
async fn a_zone_is_made_in_its_persons_org() {
    let (app, _) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let (bob, second, _) = bob_in_his_own_org(&app).await;
    assert_eq!(zone_for(&app, bob).await.org_id, second);
    assert_eq!(zone_for(&app, alice).await.org_id, 1);
}

#[tokio::test]
async fn a_zone_event_lands_in_the_persons_org() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let praksis = project(&app, "Praksis").await;
    work_zone(&app, alice, praksis).await;
    let (bob, second, kurs) = bob_in_his_own_org(&app).await;
    let zone = work_zone(&app, bob, kurs).await;
    let k = db(&app, move |c| {
        Ok(keys::create(
            c,
            utc("2026-11-01T00:00:00Z"),
            Actor::User(bob),
            bob,
            HookKind::Zone,
            "Home Assistant",
        )?
        .key)
    })
    .await;
    let body = serde_json::json!({
        "zone": zone.public_id, "event": "enter", "at": "2026-12-10T08:00:00+01:00"
    })
    .to_string();
    clock.set(thu("08:00:01"));
    let res = app
        .send(
            Request::post("/api/hooks/ha")
                .header(header::AUTHORIZATION, format!("Bearer {k}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    // Only bob's stay is recorded; his zone, entry and audit rows are in his
    // organisation.
    tick(&app, &clock, thu("08:04")).await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE source = 'zone'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM time_entries WHERE source = 'zone'")
            .await,
        second
    );
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        1
    );
    assert_eq!(
        app.count("SELECT org_id FROM audit_log WHERE subject_kind = 'entry'")
            .await,
        second
    );
    // Nothing went to the first organisation.
    assert_eq!(
        app.count("SELECT COUNT(*) FROM time_entries WHERE org_id = 1")
            .await,
        0
    );
}

#[tokio::test]
async fn the_ticker_closes_forgotten_timers_in_every_org() {
    let (app, clock) = app().await;
    let alice = add_user(&app, "alice", "editor").await;
    let (bob, second, _) = bob_in_his_own_org(&app).await;
    // The second organisation forgets after two hours, the first after 12.
    app.exec(format!(
        "UPDATE organisations SET max_timer_hours = 2 WHERE id = {second}"
    ))
    .await;
    let started = utc("2026-12-10T05:00:00Z");
    for (user, org) in [(alice, 1), (bob, second)] {
        app.exec(format!(
            "INSERT INTO time_entries (org_id, user_id, start_at, source)
             VALUES ({org}, {user}, '2026-12-10T05:00:00Z', 'timer')"
        ))
        .await;
    }
    // Three hours later.
    tick(&app, &clock, started + SignedDuration::from_hours(3)).await;
    let state = |user: i64| {
        db(&app, move |c| {
            c.query_row(
                "SELECT end_at, status, review_reason FROM time_entries WHERE user_id = ?1",
                [user],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
        })
    };
    let (end, status, reason) = state(bob).await;
    assert_eq!(end.as_deref(), Some("2026-12-10T07:00:00Z"));
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("needs_review", Some("auto_closed"))
    );
    let (end, status, _) = state(alice).await;
    assert_eq!(
        (end, status.as_str()),
        (None, "ok"),
        "the first organisation allows 12 hours"
    );
}
