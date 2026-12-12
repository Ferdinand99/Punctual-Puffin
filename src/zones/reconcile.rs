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
//!   always recorded (`zone_refusals`, once per stay; the person sees it on
//!   the review page) and the other entries that are still ok and not taken
//!   over are marked that one time. When only the zone's own entries cover
//!   the stay, it is recorded by them: nothing is refused.
//! - A deleted zone entry leaves a tombstone over its hours
//!   (`zone_tombstones`: the entry's start to its end, or for a running one
//!   the rest of its stay): those hours are never made into an entry again,
//!   also when late events move the stay's start; the rest of a stay around
//!   them is made, marked `late_event`.
//! - An entry that takes over from a running zone entry does so for its own
//!   length: when it ends and the stay goes on, the zone makes a new piece
//!   from its end, as normal use. The takeover is recorded when it happens
//!   (`taken_over_by` on the stopped zone entry): a timer started while the
//!   zone entry ran, or another zone's entry that stopped it (a room inside
//!   a building). It stays a takeover when the person corrects the taking
//!   entry's start. A stay that grows again after a piece was cut back gets
//!   new pieces for the rest, marked `possible_duplicate`. A piece the
//!   person ended otherwise (Stop, a new end) keeps their end of the stay,
//!   also when another entry starts in the same second.
//! - Only entries that have begun (start at or before now) cut a stay: an
//!   entry typed ahead leaves the running zone entry running until its start
//!   comes, and then ends it there, with no flag.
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
//!   before the piece began) is removed (`discard` in the audit log, with
//!   its breaks), unless a person changed or approved it (a break alone does
//!   not count here): then it is kept and marked `late_event`. An entry
//!   never starts after now.
//! - An entry no derived entry belongs to, that the system made and no
//!   person touched (changed it or its breaks, or approved it), and that no
//!   part of the log backs any more (no derived entry and no time between a
//!   raw enter and leave overlaps it, and no leave was recorded while it
//!   ran: say a blip, an enter and a leave in the same second, whose enter
//!   came in alone), is removed (`discard`). Any other such entry is kept.
//!   When it is open and the log no longer has the person inside, it is
//!   closed where the log last had them (the end of the derived entry over
//!   its start, else the first leave after it) and marked `late_event`;
//!   without such a time it runs on until its deadline (`auto_closed`).
//! - An entry a person has taken over (`locked`) keeps its times. It is
//!   marked `late_event` when news in the log has the person out before the
//!   entry ends, or no longer inside at its start.
//!
//! Late events for hours before the zone last started making entries are
//! not made into entries (a known limit): `active_since` keeps only the
//! latest start, so a stay that began while the zone was live, but whose
//! events come in after the zone was switched off or unlinked (or its
//! project archived) and on again, is recorded only from then on.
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
use crate::db::{ReviewReason, Source, Status, parse_ts_at, ts, whole_seconds, write};
use crate::entries::breaks::{breaks_for, fit_breaks, snapshot_all};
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
                    self.earlier_piece(p, d, open_elsewhere)?;
                }
                self.matched(last, d, open_elsewhere)?;
            }
        }
        for x in &existing {
            if !act.iter().any(|d| d.start == x.zone_start) {
                self.unmatched(x, open_elsewhere)?;
            }
        }
        // Make what has no entry yet: a new stay; the part of a stay that
        // went on when the zone started making entries (`active_since`),
        // which is marked for review (nothing from before it); and the rest
        // of a stay that went on past its last piece.
        let since = self.zone.active_since;
        for d in &act {
            if d.end.is_some_and(|end| end <= since) {
                continue;
            }
            let pieces = pieces_of(d);
            match pieces.last() {
                None => {
                    let reason = (d.start < since).then_some(ReviewReason::LateEvent);
                    self.make(d, d.start.max(since), reason)?;
                }
                Some(_)
                    if d.start < since
                        && pieces
                            .iter()
                            .all(|p| p.entry.start < since && p.entry.end.is_some()) =>
                {
                    self.make(d, since, Some(ReviewReason::LateEvent))?;
                }
                Some(last) => self.grow(last.entry.id, d)?,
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
    /// None` is open-ended. `except` is left out, and so are entries that
    /// start after now (typed ahead: they cut nothing yet).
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
                AND start_at <= ?6
              ORDER BY start_at, id",
            params![
                self.zone.org_id,
                self.zone.user_id,
                ts(from),
                to.map(ts),
                except,
                ts(self.now)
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
    fn earlier_piece(
        &mut self,
        x: &Seen,
        d: &Derived,
        open_elsewhere: bool,
    ) -> rusqlite::Result<()> {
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
            return self.gone(x, open_elsewhere);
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
    fn matched(&mut self, x: &Seen, d: &Derived, open_elsewhere: bool) -> rusqlite::Result<()> {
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
            return self.gone(x, open_elsewhere);
        }
        let want = d.end;
        // A running piece ends where another entry of the person has begun
        // since (one typed ahead whose start has come), as a timer start
        // would end it; no flag.
        if e.end.is_none()
            && let Some(cut) = self.first_start_after(e)?
            && want.is_none_or(|end| cut < end)
        {
            set_end(self.conn, self.now, e, Some(cut), None)?;
            self.report.updated += 1;
            return Ok(());
        }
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
                // Nor over another entry, or over hours the person deleted.
                let tombs = self.tombstone_blocks(d)?;
                !self.overlapping(old, new, Some(e.id))?.is_empty()
                    || tombs.iter().any(|t| overlaps(*t, old, new))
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

    /// The earliest start of another entry of the person that begins after
    /// running entry `e` began and at or before now.
    fn first_start_after(&self, e: &Entry) -> rusqlite::Result<Option<Timestamp>> {
        let start: Option<String> = self.conn.query_row(
            "SELECT MIN(start_at) FROM time_entries
              WHERE org_id = ?1 AND user_id = ?2 AND id <> ?3
                AND start_at > ?4 AND start_at <= ?5",
            params![
                self.zone.org_id,
                self.zone.user_id,
                e.id,
                ts(e.start),
                ts(self.now)
            ],
            |r| r.get(0),
        )?;
        start.map(|s| parse_ts_at(&s, 0)).transpose()
    }

    /// An entry no derived entry belongs to. `open_elsewhere`: the log has an
    /// open entry that belongs to no entry.
    fn unmatched(&mut self, x: &Seen, open_elsewhere: bool) -> rusqlite::Result<()> {
        let e = &x.entry;
        if self.orphan(x)? {
            return self.discard(e);
        }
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

    /// Whether entry `x`, which no derived entry belongs to, is an orphan:
    /// made and kept by the system only (no person changed it or one of its
    /// breaks, or approved it), its stay inside the act window (so the
    /// loaded log is complete for it), and no part of it backed by the log:
    /// no derived entry and no time the raw events have the person inside
    /// overlaps it, and no leave was recorded while it ran. For example a
    /// blip (an enter and a leave in the same second) whose enter came in
    /// alone: the entry made from it has no stay left at all. Such an entry
    /// is removed; one the log still backs in part is closed at the leave
    /// instead (see [`Run::unmatched`]). This needs the recorded events of
    /// at least [`LOOKBACK`]: pruning them sooner would make entries look
    /// unbacked.
    fn orphan(&self, x: &Seen) -> rusqlite::Result<bool> {
        let e = &x.entry;
        if e.locked || x.zone_start < plus(self.now, -ACT_WINDOW) {
            return Ok(false);
        }
        let span = (e.start, e.end);
        let backed = self
            .all
            .iter()
            .map(|d| (d.start, d.end))
            .chain(presence(&self.events, self.now))
            .any(|(from, to)| overlaps(span, from, to));
        // A recorded leave while the entry ran: the person was inside before
        // it (a late leave that makes the arrival a blip never takes the
        // day away).
        let end = e.end.unwrap_or(self.now);
        let left = self
            .events
            .iter()
            .any(|l| l.ev.kind == Kind::Leave && l.ev.at > e.start && l.ev.at <= end);
        if backed || left {
            return Ok(false);
        }
        Ok(!self.edited_by_person(e.id, true)?)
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
        let others = self.overlapping(from, d.end, None)?;
        let tombs = self.tombstone_blocks(d)?;
        let deleted = tombs.iter().any(|t| overlaps(*t, from, d.end));
        if others.is_empty() && !deleted {
            return self.create(d, from, d.end, reason).map(drop);
        }
        // An open zone entry stops the running entry that started before it,
        // as a stop by another. In the same second it would end where it
        // starts: it is left alone, and so is an entry a person took over.
        if let [r] = others.as_slice()
            && !deleted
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
            let made = self.create(d, d.start, d.end, None)?;
            // Another zone's entry taken over (a room inside a building):
            // that zone takes the stay back after this entry.
            if let (Some(old), Some(by)) = (stopped, made)
                && r.entry.source == Source::Zone
            {
                crate::entries::timer::record_takeover(self.conn, old, by)?;
            }
            return Ok(());
        }
        let pieces = self.pieces(d, from, &others, &tombs);
        if pieces.is_empty() {
            if others.iter().all(|y| y.entry.zone_id == Some(self.zone.id)) {
                // Only hours the person deleted, or the zone's own entries
                // (the same stay, recorded by them): nothing was refused.
                return Ok(());
            }
            // Record the refusal (always), and ask about the other entries
            // the first time. Its own zone's entries are the same stay.
            let first = self.conn.execute(
                "INSERT OR IGNORE INTO zone_refusals (zone_id, user_id, zone_start_at, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![self.zone.id, self.zone.user_id, ts(d.start), ts(self.now)],
            )? == 1;
            if first {
                self.flag_others(&others)?;
            }
            return Ok(());
        }
        // Pieces between other entries may double them: marked, and the
        // other entries are asked about once. Pieces next to deleted hours
        // only are marked as late.
        let piece_reason = if others.is_empty() {
            reason.or(Some(ReviewReason::LateEvent))
        } else {
            Some(ReviewReason::PossibleDuplicate)
        };
        for (start, end) in pieces {
            self.create(d, start, end, piece_reason)?;
        }
        self.flag_others(&others)
    }

    /// Marks the other entries of a stay `possible_duplicate` (those still
    /// ok, not taken over, and not the zone's own).
    fn flag_others(&mut self, others: &[Seen]) -> rusqlite::Result<()> {
        for y in others {
            let e = &y.entry;
            if e.zone_id != Some(self.zone.id) && !e.locked && e.status == Status::Ok {
                self.flag(e, ReviewReason::PossibleDuplicate)?;
            }
        }
        Ok(())
    }

    /// The rest of stay `d` after its last piece `last_id`, when the piece
    /// could not follow the stay (another entry or deleted hours in the
    /// way: the new pieces are marked `possible_duplicate`), or when an
    /// entry took over from it (recorded in `taken_over_by` when it started)
    /// and has ended: the zone takes the stay back from that entry's end, as
    /// normal use. A piece the person ended otherwise stays their end of the
    /// stay.
    fn grow(&mut self, last_id: i64, d: &Derived) -> rusqlite::Result<()> {
        let Some(last) = entries::get(self.conn, self.zone.org_id, last_id)? else {
            return Ok(());
        };
        let Some(end) = last.end else {
            return Ok(());
        };
        if d.end.is_some_and(|stay_end| stay_end <= end) {
            return Ok(());
        }
        let taken_over_by: Option<i64> = self.conn.query_row(
            "SELECT taken_over_by FROM time_entries WHERE id = ?1",
            params![last.id],
            |r| r.get(0),
        )?;
        let from = match taken_over_by {
            // The stay comes back after the entry that took over; while it
            // runs there is nothing to make. When it was deleted, from the
            // piece's end.
            Some(by) => match entries::get(self.conn, self.zone.org_id, by)? {
                Some(taker) => match taker.end {
                    Some(taker_end) => end.max(taker_end),
                    None => return Ok(()),
                },
                None => end,
            },
            None if last.locked => return Ok(()),
            None => end,
        };
        let from = from.max(self.zone.active_since);
        let others = self.overlapping(from, d.end, None)?;
        let tombs = self.tombstone_blocks(d)?;
        let reason = taken_over_by
            .is_none()
            .then_some(ReviewReason::PossibleDuplicate);
        for (start, piece_end) in self.pieces(d, from, &others, &tombs) {
            self.create(d, start, piece_end, reason)?;
        }
        Ok(())
    }

    /// The pieces of stay `d` from `from` on that neither `others` nor the
    /// deleted hours `tombs` cover, in order. A piece runs to where the next
    /// one of them starts (for a closed stay at most to its end); the last
    /// runs on (`None`) while the stay does and nothing comes after it.
    /// Closed pieces under [`MIN_PIECE_SECONDS`] and pieces that would start
    /// after now are left out, and so is a gap between two of the zone's own
    /// entries (the same stay, seen from another phase).
    fn pieces(
        &self,
        d: &Derived,
        from: Timestamp,
        others: &[Seen],
        tombs: &[(Timestamp, Option<Timestamp>)],
    ) -> Vec<(Timestamp, Option<Timestamp>)> {
        let mut blockers: Vec<(Timestamp, Option<Timestamp>, bool)> = others
            .iter()
            .map(|y| {
                let own = y.entry.zone_id == Some(self.zone.id);
                (y.entry.start, y.entry.end, own)
            })
            .chain(tombs.iter().map(|(start, end)| (*start, *end, false)))
            .filter(|b| b.0 <= self.now)
            .collect();
        blockers.sort_by_key(|b| b.0);
        let until = d.end.unwrap_or(self.now);
        let mut pieces: Vec<(Timestamp, Option<Timestamp>)> = Vec::new();
        let mut at = Some(from);
        let mut after_own = false;
        for (start, end, own) in blockers {
            let Some(free) = at else { break };
            if start > free && !(after_own && own) {
                pieces.push((
                    free,
                    Some(d.end.map_or(start, |stay_end| start.min(stay_end))),
                ));
            }
            at = end.map(|end| end.max(free));
            after_own = own;
        }
        if let Some(free) = at.filter(|free| *free < until || (d.end.is_none() && *free <= until)) {
            pieces.push((free, d.end));
        }
        pieces.retain(|(start, end)| {
            *start <= self.now
                && end.is_none_or(|end| end.as_second() - start.as_second() >= MIN_PIECE_SECONDS)
        });
        pieces
    }

    /// Makes an entry of stay `d` from `start` to `end` (the whole stay, or
    /// a piece of it), marked `reason` (or `auto_closed` when it ends where
    /// the stay was closed at its deadline). It never starts after now.
    /// Returns the new entry's id (`None`: nothing was left to make).
    fn create(
        &mut self,
        d: &Derived,
        start: Timestamp,
        end: Option<Timestamp>,
        reason: Option<ReviewReason>,
    ) -> rusqlite::Result<Option<i64>> {
        let start = start.min(self.now);
        if end.is_some_and(|end| end <= start) {
            return Ok(None);
        }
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
        Ok(Some(id))
    }

    /// The hours of the zone the person deleted, as they bear on stay `d`:
    /// a deleted closed entry covers its own hours; a deleted running entry
    /// covers the rest of its stay, and for other stays only the hours up to
    /// its deletion. Each delete has its own tombstone.
    fn tombstone_blocks(
        &self,
        d: &Derived,
    ) -> rusqlite::Result<Vec<(Timestamp, Option<Timestamp>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT zone_start_at, from_at, zone_end_at, created_at
               FROM zone_tombstones WHERE zone_id = ?1",
        )?;
        let rows: Vec<(String, String, Option<String>, String)> = stmt
            .query_map(params![self.zone.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (stay, from, end, created) in rows {
            let from = parse_ts_at(&from, 1)?;
            let end = match end {
                Some(end) => Some(parse_ts_at(&end, 2)?),
                None if parse_ts_at(&stay, 0)? == d.start => None,
                None => Some(parse_ts_at(&created, 3)?),
            };
            out.push((from, end));
        }
        Ok(out)
    }

    /// Whether a person ever touched entry `id`: changed it (its times,
    /// project, description or tags) or approved it, and with `breaks`, also
    /// changed one of its breaks (Pause and Resume count).
    fn edited_by_person(&self, id: i64, breaks: bool) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM audit_log
                             WHERE actor_user_id IS NOT NULL
                               AND ((subject_kind = 'entry' AND subject_id = ?1)
                                 OR (?2 AND subject_kind = 'break'
                                     AND (json_extract(before_json, '$.entry_id') = ?1
                                       OR json_extract(after_json, '$.entry_id') = ?1))))",
            params![id, breaks],
            |r| r.get(0),
        )
    }

    /// A piece the stay no longer reaches (it now ends before the piece
    /// began). Made and kept by the system only (a break by the person
    /// aside): removed, with its breaks in the audit row. A person changed or
    /// approved it: kept and marked `late_event`, and an open one is then
    /// handled as an entry no stay belongs to.
    fn gone(&mut self, x: &Seen, open_elsewhere: bool) -> rusqlite::Result<()> {
        let e = &x.entry;
        if !self.edited_by_person(e.id, false)? {
            return self.discard(e);
        }
        self.flag(e, ReviewReason::LateEvent)?;
        if e.end.is_some() {
            return Ok(());
        }
        let Some(fresh) = entries::get(self.conn, self.zone.org_id, e.id)? else {
            return Ok(());
        };
        let again = Seen {
            entry: fresh,
            updated_at: self.now,
            zone_start: x.zone_start,
        };
        self.unmatched(&again, open_elsewhere)
    }

    /// Removes `e`, a piece of a stay the log no longer has or an orphan, by
    /// the system (it never had a second of a stay). The audit row keeps its
    /// breaks.
    fn discard(&mut self, e: &Entry) -> rusqlite::Result<()> {
        let tags = tag_ids(self.conn, e.id)?;
        let mut snap = snapshot(e, &tags);
        snap["breaks"] = snapshot_all(&breaks_for(self.conn, e.org_id, e.id)?);
        self.conn
            .execute("DELETE FROM time_entries WHERE id = ?1", params![e.id])?;
        audit(
            self.conn,
            self.now,
            Actor::System,
            e,
            "discard",
            Some(&snap),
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

/// When the raw events up to `now` have the person inside: from an enter to
/// the next leave (`None`: still inside), with no delay or grace. The same
/// second counts as in [`machine::derive`]: an enter and a leave from
/// outside cancel each other, otherwise the leave comes first. A log that
/// opens with a leave (and no enter in that second) had the person inside
/// from before it.
fn presence(events: &[Logged], now: Timestamp) -> Vec<(Timestamp, Option<Timestamp>)> {
    let mut evs: Vec<Ev> = events
        .iter()
        .map(|l| l.ev)
        .filter(|ev| ev.at <= now)
        .collect();
    evs.sort_by_key(|ev| (ev.at, ev.kind == Kind::Enter));
    let mut out = Vec::new();
    let mut inside: Option<Timestamp> = None;
    let mut i = 0;
    while let Some(at) = evs.get(i).map(|ev| ev.at) {
        let opening = i == 0;
        let (mut enter, mut leave) = (false, false);
        while let Some(ev) = evs.get(i).filter(|ev| ev.at == at) {
            match ev.kind {
                Kind::Enter => enter = true,
                Kind::Leave => leave = true,
            }
            i += 1;
        }
        if opening && leave && !enter {
            out.push((Timestamp::MIN, Some(at)));
            continue;
        }
        if enter && leave && inside.is_none() {
            continue;
        }
        if leave && let Some(from) = inside.take() {
            out.push((from, Some(at)));
        }
        if enter && inside.is_none() {
            inside = Some(at);
        }
    }
    if let Some(from) = inside {
        out.push((from, None));
    }
    out
}

/// Whether the span `(start, end)` (`end = None`: open-ended) overlaps
/// `[from, to)` (`to = None`: open-ended).
fn overlaps(span: (Timestamp, Option<Timestamp>), from: Timestamp, to: Option<Timestamp>) -> bool {
    span.1.is_none_or(|end| end > from) && to.is_none_or(|to| span.0 < to)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Timestamp {
        format!("2026-12-10T{s}Z").parse().unwrap()
    }

    fn log(evs: &[(Kind, &str)]) -> Vec<Logged> {
        evs.iter()
            .map(|(kind, at)| Logged {
                ev: Ev {
                    at: t(at),
                    kind: *kind,
                },
                received: t(at),
            })
            .collect()
    }

    #[test]
    fn presence_follows_the_raw_events() {
        use Kind::{Enter, Leave};
        let now = t("18:00:00");
        // A blip cancels out, also as the log's first second.
        assert_eq!(
            presence(&log(&[(Leave, "08:00:00"), (Enter, "08:00:00")]), now),
            vec![]
        );
        // In and out, and in again (still inside).
        assert_eq!(
            presence(
                &log(&[
                    (Enter, "08:00:00"),
                    (Leave, "12:00:00"),
                    (Enter, "13:00:00")
                ]),
                now
            ),
            vec![(t("08:00:00"), Some(t("12:00:00"))), (t("13:00:00"), None)]
        );
        // Out and straight back in within one second: the spans touch.
        assert_eq!(
            presence(
                &log(&[
                    (Enter, "08:00:00"),
                    (Enter, "09:00:00"),
                    (Leave, "09:00:00")
                ]),
                now
            ),
            vec![(t("08:00:00"), Some(t("09:00:00"))), (t("09:00:00"), None)]
        );
        // A log that opens with a leave had the person inside before it.
        assert_eq!(
            presence(&log(&[(Leave, "07:00:00")]), now),
            vec![(Timestamp::MIN, Some(t("07:00:00")))]
        );
        // Events after now are not counted yet.
        assert_eq!(presence(&log(&[(Enter, "19:00:00")]), now), vec![]);
    }
}
