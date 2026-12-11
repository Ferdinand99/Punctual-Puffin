//! Zones in the database: the model, the event log and its outcomes, and the
//! machine fed from the log.

mod common;

use std::sync::Arc;

use common::{App, add_user};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use punctual_puffin::audit::{Actor, Subject, for_subject};
use punctual_puffin::clock::{Clock, ManualClock};
use punctual_puffin::zones::machine::{ACT_WINDOW, Derived, Kind, LOOKBACK, derive_window};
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
