//! Keeps a zone's entries in step with its event log.
//!
//! [`reconcile`] runs the machine over the zone's recorded events from
//! `now - LOOKBACK` on ([`machine::derive_window`]) and compares the result
//! with the zone's entries in the act window (`now - ACT_WINDOW`). Every zone
//! entry keeps the start of the stay it was made from (`zone_start_at`,
//! never edited), and the entries of a stay (one, or one per piece, see
//! below) belong to the derived entry with that start. Then, all in one
//! transaction:
//!
//! - A derived entry without an entry is made (`source = zone`, the zone's
//!   project and tags, by the system); one closed at its deadline is marked
//!   `auto_closed`. When the person has another running entry that started
//!   before it, that one is stopped at the zone entry's start as a stop by
//!   another (`stopped_by_other`).
//! - It is never made over another entry of the person. Every piece of the
//!   stay that no other entry covers becomes an entry of its own, marked
//!   `possible_duplicate` (closed pieces under [`MIN_PIECE_SECONDS`] are
//!   left out), and the other entries are marked `possible_duplicate` once.
//!   When no piece is left (or a running entry cannot be stopped: it started
//!   in the same second or later, or a person took it over), the refusal is
//!   always recorded (`zone_refusals`, once per stay) and the other entries
//!   that are still ok and not taken over are marked that one time.
//! - A deleted zone entry leaves a tombstone over its stay
//!   (`zone_tombstones`, start to end): no stay of the zone that overlaps it
//!   is made again, also when late events move the stay's start.
//! - Only what lies after the zone last started making entries
//!   (`zones.active_since`: made, switched on, linked to a project, or its
//!   project unarchived) is made. A stay that went on at that moment is made
//!   from then, marked `late_event`; an entry that ended by then (for
//!   example when the zone was switched off) is never made longer.
//! - An entry whose derived end differs gets the new end, unless a later end
//!   would run into another entry of the person (then it is only marked). An
//!   entry that was closed already is marked `late_event` (also when it was
//!   `auto_closed`); an open entry that closes at its deadline is marked
//!   `auto_closed`. A piece that the stay no longer reaches (it now ends
//!   before the piece began) is removed (`discard` in the audit log).
//! - An entry no derived entry belongs to is never deleted. When it is open
//!   and the log no longer has the person inside, it is closed where the log
//!   last had them (the end of the derived entry over its start, else the
//!   first leave after it) and marked `late_event`; without such a time it
//!   runs on until its deadline (`auto_closed`).
//! - An entry a person has taken over (`locked`) keeps its times. It is
//!   marked `late_event` when news in the log has the person out before the
//!   entry ends, or no longer inside at its start.
//!
//! An existing entry is only marked for news: the derived answer is compared
//! with the one the log gave with the events received before the entry was
//! last written, under the rules in force then. So an approved entry is
//! marked again only when a later event or rule change really changes it.
//!
//! A zone without the midnight rule and a person who stays in it for days:
//! the window's edge can move the phase of the derived 12-hour entries (see
//! [`machine::LOOKBACK`]). Such derived entries belong to no entry and
//! overlap the zone's own entries, so they make nothing; where an own entry
//! was closed at its deadline while the stay went on, the rest of the stay
//! becomes an entry marked `possible_duplicate`, so the gap is marked where
//! it is.

use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, params};

use super::Zone;
use super::machine::{self, ACT_WINDOW, Derived, Ev, Kind, LOOKBACK, Rules, derive_window};
use crate::audit::Actor;
use crate::db::{ReviewReason, Status, parse_ts_at, ts, whole_seconds, write};
use crate::entries::breaks::fit_breaks;
use crate::entries::timer::{StopReason, stop_timer_at};
use crate::entries::{self, Entry, audit, snapshot, tag_ids};

/// The shortest piece of a stay that becomes an entry of its own, in
/// seconds (see [`reconcile`]).
pub const MIN_PIECE_SECONDS: i64 = 60;

/// What [`reconcile`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Entries made.
    pub created: usize,
    /// Entries whose times changed (including another running entry that a
    /// zone entry stopped).
    pub updated: usize,
    /// Entries only marked for review.
    pub flagged: usize,
}

impl std::ops::AddAssign for Report {
    fn add_assign(&mut self, other: Report) {
        self.created += other.created;
        self.updated += other.updated;
        self.flagged += other.flagged;
    }
}

/// Brings the entries of zone `zone` in line with its event log at `now`
/// (see the module). The zone is read again inside the transaction, and its
/// rules are taken from it in the time zone of `rules`. A zone that makes no
/// entries (switched off, no project, or an archived project) only logs: its
/// open entry, if any, is closed for review ([`close_open`]).
pub fn reconcile(
    conn: &Connection,
    zone: &Zone,
    rules: &Rules,
    now: Timestamp,
) -> rusqlite::Result<Report> {
    let now = whole_seconds(now);
    write(conn, || {
        let Some(zone) = super::get(conn, zone.id)? else {
            return Ok(Report::default());
        };
        if !makes_entries(conn, &zone)? {
            return Ok(Report {
                updated: close_open(conn, zone.id, now)?,
                ..Report::default()
            });
        }
        let rules = super::rules(&zone, rules.tz.clone());
        let mut run = Run::load(conn, &zone, &rules, now)?;
        run.go()?;
        Ok(run.report)
    })
}

/// Whether `zone` makes entries: switched on, with a project that is not
/// archived.
fn makes_entries(conn: &Connection, zone: &Zone) -> rusqlite::Result<bool> {
    let Some(project) = zone.project_id.filter(|_| zone.active) else {
        return Ok(false);
    };
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM projects
                         WHERE id = ?1 AND org_id = ?2 AND archived = 0)",
        params![project, zone.org_id],
        |r| r.get(0),
    )
}

/// Closes the open entries of zone `zone_id` that no person has taken over,
/// at `at` (one second after the start at the earliest), and marks them for
/// review (`auto_closed`). For a zone that stops making entries: switched
/// off, deleted, unlinked from its project or with its project archived.
/// Returns how many were closed.
pub fn close_open(conn: &Connection, zone_id: i64, at: Timestamp) -> rusqlite::Result<usize> {
    let at = whole_seconds(at);
    write(conn, || {
        let mut stmt = conn.prepare(
            "SELECT org_id, id FROM time_entries
              WHERE zone_id = ?1 AND end_at IS NULL AND locked = 0",
        )?;
        let open: Vec<(i64, i64)> = stmt
            .query_map(params![zone_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut closed = 0;
        for (org_id, id) in open {
            let Some(e) = entries::get(conn, org_id, id)? else {
                continue;
            };
            let end = at.max(plus(e.start, SignedDuration::from_secs(1)));
            set_end(conn, at, &e, Some(end), Some(ReviewReason::AutoClosed))?;
            closed += 1;
        }
        Ok(closed)
    })
}

/// A recorded event and when it came in.
struct Logged {
    ev: Ev,
    received: Timestamp,
}

/// An entry with the time it was last written and the start of its stay.
struct Seen {
    entry: Entry,
    updated_at: Timestamp,
    /// `zone_start_at` (the entry's start for an entry without one).
    zone_start: Timestamp,
}

struct Run<'a> {
    conn: &'a Connection,
    zone: &'a Zone,
    rules: &'a Rules,
    now: Timestamp,
    events: Vec<Logged>,
    /// Every derived entry over the loaded log, also those that start before
    /// the act window (they still cover entries inside it).
    all: Vec<Derived>,
    /// The derived entries in the act window.
    act: Vec<Derived>,
    /// The zone's rule changes, oldest first: when, and the rules before.
    rule_changes: Vec<(Timestamp, Rules)>,
    /// The derived entries the log gave with only the events received
    /// before a time (under the rules in force then), by that time.
    known: HashMap<Timestamp, Vec<Derived>>,
    report: Report,
}

impl<'a> Run<'a> {
    fn load(
        conn: &'a Connection,
        zone: &'a Zone,
        rules: &'a Rules,
        now: Timestamp,
    ) -> rusqlite::Result<Run<'a>> {
        let events = load_events(conn, zone.id, plus(now, -LOOKBACK))?;
        let evs: Vec<Ev> = events.iter().map(|l| l.ev).collect();
        let all = machine::derive(&evs, rules, now);
        let act = derive_window(&evs, rules, now);
        Ok(Run {
            conn,
            zone,
            rules,
            now,
            rule_changes: rule_changes(conn, zone.id, rules)?,
            events,
            all,
            act,
            known: HashMap::new(),
            report: Report::default(),
        })
    }

    fn go(&mut self) -> rusqlite::Result<()> {
        let existing = self.zone_entries()?;
        let act = self.act.clone();
        let pieces_of = |d: &Derived| -> Vec<&Seen> {
            existing
                .iter()
                .filter(|x| x.zone_start == d.start)
                .collect()
        };
        let open_elsewhere = act
            .iter()
            .any(|d| d.end.is_none() && pieces_of(d).is_empty());
        // Close and change first, then make: an entry that closes at
        // midnight and the next one that starts at midnight touch, and the
        // first must be closed before the second may run.
        for d in &act {
            if let Some((last, earlier)) = pieces_of(d).split_last() {
                for p in earlier {
                    self.earlier_piece(p, d)?;
                }
                self.matched(last, d)?;
            }
        }
        for x in &existing {
            if !act.iter().any(|d| d.start == x.zone_start) {
                self.unmatched(x, open_elsewhere)?;
            }
        }
        // Make what has no entry yet: a new stay, and the part of a stay that
        // went on when the zone started making entries (`active_since`),
        // which is marked for review. Nothing from before it.
        let since = self.zone.active_since;
        for d in &act {
            if d.end.is_some_and(|end| end <= since) {
                continue;
            }
            let pieces = pieces_of(d);
            if pieces.is_empty() {
                let reason = (d.start < since).then_some(ReviewReason::LateEvent);
                self.make(d, d.start.max(since), reason)?;
            } else if d.start < since && pieces.iter().all(|p| p.entry.start < since) {
                self.make(d, since, Some(ReviewReason::LateEvent))?;
            }
        }
        Ok(())
    }

    /// The zone's entries whose stay starts in the act window, and an open
    /// one of any age, oldest first.
    fn zone_entries(&self) -> rusqlite::Result<Vec<Seen>> {
        let act_from = plus(self.now, -ACT_WINDOW);
        self.seen(
            "SELECT id, updated_at, COALESCE(zone_start_at, start_at) FROM time_entries
              WHERE org_id = ?1 AND user_id = ?2 AND zone_id = ?3 AND source = 'zone'
                AND (COALESCE(zone_start_at, start_at) >= ?4 OR end_at IS NULL)
              ORDER BY COALESCE(zone_start_at, start_at), start_at, id",
            params![
                self.zone.org_id,
                self.zone.user_id,
                self.zone.id,
                ts(act_from)
            ],
        )
    }

    /// The person's entries (any source) that overlap `[from, to)`; `to =
    /// None` is open-ended. `except` is left out.
    fn overlapping(
        &self,
        from: Timestamp,
        to: Option<Timestamp>,
        except: Option<i64>,
    ) -> rusqlite::Result<Vec<Seen>> {
        self.seen(
            "SELECT id, updated_at, COALESCE(zone_start_at, start_at) FROM time_entries
              WHERE org_id = ?1 AND user_id = ?2
                AND (?4 IS NULL OR start_at < ?4)
                AND (end_at IS NULL OR end_at > ?3)
                AND id IS NOT ?5
              ORDER BY start_at, id",
            params![
                self.zone.org_id,
                self.zone.user_id,
                ts(from),
                to.map(ts),
                except
            ],
        )
    }

    fn seen(&self, sql: &str, args: impl rusqlite::Params) -> rusqlite::Result<Vec<Seen>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows: Vec<(i64, String, String)> = stmt
            .query_map(args, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, updated_at, zone_start) in rows {
            if let Some(entry) = entries::get(self.conn, self.zone.org_id, id)? {
                out.push(Seen {
                    entry,
                    updated_at: parse_ts_at(&updated_at, 1)?,
                    zone_start: parse_ts_at(&zone_start, 2)?,
                });
            }
        }
        Ok(out)
    }

    /// The derived entries the log gave with the events received before
    /// `seen`, under the rules in force at `seen` (at the same `now` and with
    /// the same window). An event or rule change in the same second counts
    /// as not seen.
    fn known(&mut self, seen: Timestamp) -> &[Derived] {
        let (events, now) = (&self.events, self.now);
        let rules = self
            .rule_changes
            .iter()
            .find(|(at, _)| *at >= seen)
            .map_or(self.rules, |(_, before)| before);
        self.known.entry(seen).or_insert_with(|| {
            let evs: Vec<Ev> = events
                .iter()
                .filter(|l| l.received < seen)
                .map(|l| l.ev)
                .collect();
            derive_window(&evs, rules, now)
        })
    }

    /// Whether the derived entry for the stay starting at `start`
    /// (`now_derived`, or none) is news to an entry last written at `seen`.
    fn is_news(
        &mut self,
        seen: Timestamp,
        start: Timestamp,
        now_derived: Option<&Derived>,
    ) -> bool {
        let then = self.known(seen).iter().find(|d| d.start == start).copied();
        then.as_ref() != now_derived
    }

    /// A piece of a stay that other entries cut into, other than its last:
    /// its end stays where the next entry began, unless the stay now ends
    /// before it.
    fn earlier_piece(&mut self, x: &Seen, d: &Derived) -> rusqlite::Result<()> {
        let e = &x.entry;
        let (Some(stay_end), Some(end)) = (d.end, e.end) else {
            return Ok(());
        };
        if stay_end >= end {
            return Ok(());
        }
        if e.locked {
            if e.status == Status::Ok && self.is_news(x.updated_at, x.zone_start, Some(d)) {
                self.flag(e, ReviewReason::LateEvent)?;
            }
            return Ok(());
        }
        if stay_end <= e.start {
            return self.discard(e);
        }
        set_end(
            self.conn,
            self.now,
            e,
            Some(stay_end),
            Some(ReviewReason::LateEvent),
        )?;
        self.report.updated += 1;
        Ok(())
    }

    /// An entry and the derived entry of its stay (the last piece, when other
    /// entries cut the stay into pieces).
    fn matched(&mut self, x: &Seen, d: &Derived) -> rusqlite::Result<()> {
        let e = &x.entry;
        if e.locked {
            // The person's times stand. Ask them only when news has the person
            // out before the entry ends (a longer stay in the log does not
            // make their shorter entry wrong).
            let out_earlier = d.end.is_some_and(|de| e.end.is_none_or(|ee| de < ee));
            if out_earlier
                && e.status == Status::Ok
                && self.is_news(x.updated_at, x.zone_start, Some(d))
            {
                self.flag(e, ReviewReason::LateEvent)?;
            }
            return Ok(());
        }
        // The stay now ends before this piece of it began (a piece starts
        // after another entry, see `make`): nothing of it is left.
        if d.end.is_some_and(|end| end <= e.start) {
            return self.discard(e);
        }
        let want = d.end;
        if e.end == want {
            return Ok(());
        }
        let blocked = match (e.end, want) {
            // Closing: the entry only gets shorter.
            (None, Some(end)) => {
                let reason = d.auto_closed.then_some(ReviewReason::AutoClosed);
                set_end(self.conn, self.now, e, Some(end), reason)?;
                self.report.updated += 1;
                return Ok(());
            }
            // Shorter.
            (Some(old), Some(new)) if new < old => false,
            // Longer, or running again. An entry that ended before the zone
            // last started making entries (switched off) is never made longer.
            (Some(old), new) => {
                if old <= self.zone.active_since {
                    return Ok(());
                }
                !self.overlapping(old, new, Some(e.id))?.is_empty()
            }
            (None, None) => return Ok(()),
        };
        if blocked {
            // Longer would run into another entry: leave it, ask the person.
            if e.status == Status::Ok && self.is_news(x.updated_at, x.zone_start, Some(d)) {
                self.flag(e, ReviewReason::LateEvent)?;
            }
            return Ok(());
        }
        set_end(self.conn, self.now, e, want, Some(ReviewReason::LateEvent))?;
        self.report.updated += 1;
        Ok(())
    }

    /// An entry no derived entry belongs to. `open_elsewhere`: the log has an
    /// open entry that belongs to no entry.
    fn unmatched(&mut self, x: &Seen, open_elsewhere: bool) -> rusqlite::Result<()> {
        let e = &x.entry;
        let news = e.status == Status::Ok && self.is_news(x.updated_at, x.zone_start, None);
        if e.locked || e.end.is_some() {
            if news {
                self.flag(e, ReviewReason::LateEvent)?;
            }
            return Ok(());
        }
        let deadline = self.rules.deadline(x.zone_start);
        // A derived entry that has the person inside at the entry's start.
        let covering = self
            .all
            .iter()
            .find(|d| d.start <= e.start && d.end.is_none_or(|end| end > e.start))
            .copied();
        // The same stay, seen from another phase (see the module): the
        // entry runs on until its own deadline.
        let same_stay = match covering {
            Some(c) => c.end.is_none() || open_elsewhere,
            None => false,
        };
        // Otherwise the log no longer has the person inside: the entry ends
        // where the log last had them, or at their first leave after it.
        let evidence = if same_stay {
            None
        } else {
            covering.and_then(|c| c.end).or_else(|| {
                self.events
                    .iter()
                    .map(|l| l.ev)
                    .filter(|ev| ev.kind == Kind::Leave && ev.at > e.start && ev.at <= self.now)
                    .map(|ev| ev.at)
                    .min()
            })
        };
        let (end, reason) = match evidence {
            Some(end) if end > e.start && end < deadline => (end, ReviewReason::LateEvent),
            _ if deadline <= self.now && deadline > e.start => (deadline, ReviewReason::AutoClosed),
            _ => {
                // Nothing says the person left: it runs on.
                if news {
                    self.flag(e, ReviewReason::LateEvent)?;
                }
                return Ok(());
            }
        };
        set_end(self.conn, self.now, e, Some(end), Some(reason))?;
        self.report.updated += 1;
        Ok(())
    }

    /// Makes the entries of stay `d` from `from` on (its start, or
    /// `active_since` for a stay that went on when the zone started making
    /// entries, marked `reason`).
    fn make(
        &mut self,
        d: &Derived,
        from: Timestamp,
        reason: Option<ReviewReason>,
    ) -> rusqlite::Result<()> {
        if self.tombstoned(d)? {
            return Ok(());
        }
        let others = self.overlapping(from, d.end, None)?;
        if others.is_empty() {
            return self.create(d, from, d.end, reason);
        }
        // An open zone entry stops the running entry that started before it,
        // as a stop by another. In the same second it would end where it
        // starts: it is left alone, and so is an entry a person took over.
        if let [r] = others.as_slice()
            && from == d.start
            && d.end.is_none()
            && r.entry.end.is_none()
            && r.entry.zone_id != Some(self.zone.id)
            && !r.entry.locked
            && r.entry.start < d.start
        {
            let stopped = stop_timer_at(
                self.conn,
                self.now,
                d.start,
                Actor::System,
                self.zone.org_id,
                self.zone.user_id,
                StopReason::Other,
            )
            .map_err(entry_error)?;
            if stopped.is_some() {
                self.report.updated += 1;
            }
            return self.create(d, d.start, d.end, None);
        }
        // Every piece of the stay that no other entry covers becomes an
        // entry (closed pieces under a minute are left out); the last runs
        // on while the stay does and nothing comes after it.
        // A gap between two of the zone's own entries is left alone: they
        // are the same stay, seen from another phase (see the module).
        let own = |y: &Seen| y.entry.zone_id == Some(self.zone.id);
        let until = d.end.unwrap_or(self.now);
        let mut pieces: Vec<(Timestamp, Option<Timestamp>)> = Vec::new();
        let mut at = Some(from);
        let mut after_own = false;
        for y in &others {
            let Some(free) = at else { break };
            if y.entry.start > free && !(after_own && own(y)) {
                pieces.push((free, Some(y.entry.start.min(until))));
            }
            at = y.entry.end.map(|end| end.max(free));
            after_own = own(y);
        }
        if let Some(free) = at.filter(|free| *free < until || (d.end.is_none() && *free <= until)) {
            pieces.push((free, d.end));
        }
        pieces.retain(|(start, end)| {
            end.is_none_or(|end| end.as_second() - start.as_second() >= MIN_PIECE_SECONDS)
        });
        // The other entries are asked about once: when the pieces are made,
        // or when the refusal (no piece) is first recorded. The refusal is
        // recorded whatever state they are in.
        let first = if pieces.is_empty() {
            self.conn.execute(
                "INSERT OR IGNORE INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![self.zone.id, self.zone.user_id, ts(d.start), ts(self.now)],
            )? == 1
        } else {
            true
        };
        for (start, end) in pieces {
            self.create(d, start, end, Some(ReviewReason::PossibleDuplicate))?;
        }
        if first {
            // Its own zone's entries are the same stay.
            for y in others {
                let e = &y.entry;
                if e.zone_id != Some(self.zone.id) && !e.locked && e.status == Status::Ok {
                    self.flag(e, ReviewReason::PossibleDuplicate)?;
                }
            }
        }
        Ok(())
    }

    /// Makes an entry of stay `d` from `start` to `end` (the whole stay, or
    /// a piece of it), marked `reason` (or `auto_closed` when it ends where
    /// the stay was closed at its deadline).
    fn create(
        &mut self,
        d: &Derived,
        start: Timestamp,
        end: Option<Timestamp>,
        reason: Option<ReviewReason>,
    ) -> rusqlite::Result<()> {
        let closed_at_deadline = d.auto_closed && end == d.end;
        let reason = reason.or(closed_at_deadline.then_some(ReviewReason::AutoClosed));
        let status = if reason.is_some() {
            Status::NeedsReview
        } else {
            Status::Ok
        };
        let z = self.zone;
        self.conn.execute(
            "INSERT INTO time_entries
                 (org_id, user_id, project_id, description, start_at, end_at, source,
                  status, review_reason, zone_id, zone_start_at, created_by, updated_by,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, '', ?4, ?5, 'zone', ?6, ?7, ?8, ?9, NULL, NULL, ?10, ?10)",
            params![
                z.org_id,
                z.user_id,
                z.project_id,
                ts(start),
                end.map(ts),
                status.as_str(),
                reason.map(|r| r.as_str()),
                z.id,
                ts(d.start),
                ts(self.now),
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        for tag in &z.tag_ids {
            self.conn.execute(
                "INSERT INTO entry_tags (entry_id, tag_id) VALUES (?1, ?2)",
                params![id, tag],
            )?;
        }
        let created =
            entries::get(self.conn, z.org_id, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        audit(
            self.conn,
            self.now,
            Actor::System,
            &created,
            "create",
            None,
            Some(&snapshot(&created, &z.tag_ids)),
        )?;
        self.report.created += 1;
        Ok(())
    }

    /// Whether stay `d` overlaps a deleted stay of the zone (it is then
    /// never made again, also when late events moved its start).
    fn tombstoned(&self, d: &Derived) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM zone_tombstones
                             WHERE zone_id = ?1 AND zone_end_at > ?2
                               AND (?3 IS NULL OR zone_start_at < ?3))",
            params![self.zone.id, ts(d.start), d.end.map(ts)],
            |r| r.get(0),
        )
    }

    /// Removes `e`, a piece of a stay the log no longer has, by the system
    /// (it never had a second of the stay).
    fn discard(&mut self, e: &Entry) -> rusqlite::Result<()> {
        let tags = tag_ids(self.conn, e.id)?;
        self.conn
            .execute("DELETE FROM time_entries WHERE id = ?1", params![e.id])?;
        audit(
            self.conn,
            self.now,
            Actor::System,
            e,
            "discard",
            Some(&snapshot(e, &tags)),
            None,
        )?;
        self.report.updated += 1;
        Ok(())
    }

    /// Marks `e` for review with `reason` (keeping an earlier reason, see
    /// [`flagged`]); counts it when that changes anything.
    fn flag(&mut self, e: &Entry, reason: ReviewReason) -> rusqlite::Result<()> {
        let (status, review_reason) = flagged(e, Some(reason));
        if (status, review_reason) == (e.status, e.review_reason) {
            return Ok(());
        }
        let tags = tag_ids(self.conn, e.id)?;
        self.conn.execute(
            "UPDATE time_entries
                SET status = ?2, review_reason = ?3, updated_by = NULL, updated_at = ?4
              WHERE id = ?1",
            params![
                e.id,
                status.as_str(),
                review_reason.map(|r| r.as_str()),
                ts(self.now)
            ],
        )?;
        let after = Entry {
            status,
            review_reason,
            updated_by: None,
            ..e.clone()
        };
        audit(
            self.conn,
            self.now,
            Actor::System,
            &after,
            "flag",
            Some(&snapshot(e, &tags)),
            Some(&snapshot(&after, &tags)),
        )?;
        self.report.flagged += 1;
        Ok(())
    }
}

/// The status an entry gets when the app asks for a look for `reason`. An
/// entry that already needs one keeps its reason, except that a late event
/// replaces `auto_closed` (the end is then a real leave, or was moved).
fn flagged(e: &Entry, reason: Option<ReviewReason>) -> (Status, Option<ReviewReason>) {
    match (e.status, e.review_reason, reason) {
        (_, _, None) => (e.status, e.review_reason),
        (Status::Ok, _, Some(r)) => (Status::NeedsReview, Some(r)),
        (Status::NeedsReview, Some(ReviewReason::AutoClosed), Some(ReviewReason::LateEvent)) => {
            (Status::NeedsReview, Some(ReviewReason::LateEvent))
        }
        (Status::NeedsReview, _, Some(_)) => (e.status, e.review_reason),
    }
}

/// Gives `e` the end `end` (`None`: it runs again), written at `now` by the
/// system, with its breaks made to fit, and marks it with `reason`.
fn set_end(
    conn: &Connection,
    now: Timestamp,
    e: &Entry,
    end: Option<Timestamp>,
    reason: Option<ReviewReason>,
) -> rusqlite::Result<()> {
    let tags = tag_ids(conn, e.id)?;
    if let Some(end) = end {
        fit_breaks(conn, now, Actor::System, e, end)?;
    }
    let (status, review_reason) = flagged(e, reason);
    conn.execute(
        "UPDATE time_entries
            SET end_at = ?2, status = ?3, review_reason = ?4, updated_by = NULL, updated_at = ?5
          WHERE id = ?1",
        params![
            e.id,
            end.map(ts),
            status.as_str(),
            review_reason.map(|r| r.as_str()),
            ts(now)
        ],
    )?;
    let after = Entry {
        end,
        status,
        review_reason,
        updated_by: None,
        ..e.clone()
    };
    let action = if reason == Some(ReviewReason::AutoClosed) {
        "auto_close"
    } else {
        "update"
    };
    audit(
        conn,
        now,
        Actor::System,
        &after,
        action,
        Some(&snapshot(e, &tags)),
        Some(&snapshot(&after, &tags)),
    )?;
    Ok(())
}

/// The recorded events of zone `zone_id` that happened at or after `from`,
/// with the time each came in.
fn load_events(conn: &Connection, zone_id: i64, from: Timestamp) -> rusqlite::Result<Vec<Logged>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, occurred_at, received_at FROM zone_events
          WHERE zone_id = ?1 AND outcome = 'recorded' AND occurred_at >= ?2
          ORDER BY occurred_at, id",
    )?;
    stmt.query_map(params![zone_id, ts(from)], |r| {
        let kind: String = r.get(0)?;
        let kind = Kind::parse(&kind).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                format!("not an event kind ({kind:?})").into(),
            )
        })?;
        Ok(Logged {
            ev: Ev {
                at: parse_ts_at(&r.get::<_, String>(1)?, 1)?,
                kind,
            },
            received: parse_ts_at(&r.get::<_, String>(2)?, 2)?,
        })
    })?
    .collect()
}

/// The zone's rule changes (delay, grace, longest entry, midnight) from the
/// audit log, oldest first: when, and the rules before (in the time zone of
/// `current`).
fn rule_changes(
    conn: &Connection,
    zone_id: i64,
    current: &Rules,
) -> rusqlite::Result<Vec<(Timestamp, Rules)>> {
    let mut stmt = conn.prepare(
        "SELECT at,
                json_extract(before_json, '$.enter_delay_s'),
                json_extract(before_json, '$.leave_grace_s'),
                json_extract(before_json, '$.max_open_h'),
                json_extract(before_json, '$.close_at_midnight')
           FROM audit_log
          WHERE subject_kind = 'zone' AND subject_id = ?1 AND action = 'update'
            AND (json_extract(before_json, '$.enter_delay_s')
                     IS NOT json_extract(after_json, '$.enter_delay_s')
              OR json_extract(before_json, '$.leave_grace_s')
                     IS NOT json_extract(after_json, '$.leave_grace_s')
              OR json_extract(before_json, '$.max_open_h')
                     IS NOT json_extract(after_json, '$.max_open_h')
              OR json_extract(before_json, '$.close_at_midnight')
                     IS NOT json_extract(after_json, '$.close_at_midnight'))
          ORDER BY at, id",
    )?;
    stmt.query_map(params![zone_id], |r| {
        Ok((
            parse_ts_at(&r.get::<_, String>(0)?, 0)?,
            Rules {
                enter_delay: SignedDuration::from_secs(r.get(1)?),
                leave_grace: SignedDuration::from_secs(r.get(2)?),
                max_open: SignedDuration::from_hours(r.get(3)?),
                close_at_midnight: r.get(4)?,
                tz: current.tz.clone(),
            },
        ))
    })?
    .collect()
}

/// An entry error from stopping the running entry, as a database error (the
/// checks before the stop rule out the others).
fn entry_error(e: entries::EntryError) -> rusqlite::Error {
    match e {
        entries::EntryError::Db(e) => e,
        other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
    }
}

/// `t + d`, clamped to the range of [`Timestamp`].
fn plus(t: Timestamp, d: SignedDuration) -> Timestamp {
    t.checked_add(d).unwrap_or(if d.is_negative() {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}
