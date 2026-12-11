//! The zone state machine: a pure function from one zone's event log to the
//! entries the log stands for.
//!
//! [`derive`] sorts the events first, so late and out-of-order webhooks give
//! the same answer as if they had come in order, and running it again over the
//! same log always gives the same entries. The rules:
//!
//! - An entry starts when the person has been inside for `enter_delay`
//!   (3 minutes), and its start is the time they came in. Driving past (out
//!   again before the delay is over) gives nothing.
//! - An entry ends when the person has been outside for `leave_grace`
//!   (10 minutes), and its end is the time they went out. Back inside within
//!   the grace, the same entry goes on (GPS jumping at the edge of the zone).
//! - An entry that is still open at its deadline (`max_open` after the start,
//!   or local midnight when `close_at_midnight` is set, whichever comes first)
//!   is closed at the deadline and marked `auto_closed`, so that the person
//!   checks it. Midnight is the organisation's local midnight, so it follows
//!   daylight saving time.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

/// How a zone turns events into entries.
#[derive(Debug, Clone)]
pub struct Rules {
    /// How long a person must stay inside before an entry starts.
    pub enter_delay: SignedDuration,
    /// How long a person must stay outside before an entry ends.
    pub leave_grace: SignedDuration,
    /// The longest an entry stays open before it is closed for review.
    pub max_open: SignedDuration,
    /// Whether an open entry is closed for review at local midnight.
    pub close_at_midnight: bool,
    /// The organisation's time zone (for midnight).
    pub tz: TimeZone,
}

impl Rules {
    /// The default delay before an entry starts: 3 minutes.
    pub const ENTER_DELAY: SignedDuration = SignedDuration::from_secs(180);
    /// The default grace before an entry ends: 10 minutes.
    pub const LEAVE_GRACE: SignedDuration = SignedDuration::from_secs(600);
    /// The default longest open entry: 12 hours.
    pub const MAX_OPEN: SignedDuration = SignedDuration::from_hours(12);

    /// The default rules (3 minutes, 10 minutes, 12 hours, close at midnight)
    /// in the time zone `tz`.
    pub fn standard(tz: TimeZone) -> Rules {
        Rules {
            enter_delay: Self::ENTER_DELAY,
            leave_grace: Self::LEAVE_GRACE,
            max_open: Self::MAX_OPEN,
            close_at_midnight: true,
            tz,
        }
    }

    /// When an entry that started at `start` is closed at the latest:
    /// `max_open` after the start, or the next local midnight when
    /// `close_at_midnight` is set, whichever comes first.
    pub fn deadline(&self, start: Timestamp) -> Timestamp {
        let cap = plus(start, self.max_open);
        if self.close_at_midnight {
            cap.min(next_midnight(start, &self.tz))
        } else {
            cap
        }
    }
}

/// What happened at the edge of the zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Enter,
    Leave,
}

impl Kind {
    /// The text stored in `zone_events.kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Enter => "enter",
            Kind::Leave => "leave",
        }
    }

    /// The kind stored as `s`, or `None` for anything else.
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "enter" => Some(Kind::Enter),
            "leave" => Some(Kind::Leave),
            _ => None,
        }
    }
}

/// One event: the person went in or out at `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ev {
    pub at: Timestamp,
    pub kind: Kind,
}

/// An entry the events stand for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Derived {
    /// When the person came in.
    pub start: Timestamp,
    /// When the person went out, the deadline when the entry was closed for
    /// them, or `None` while it is open.
    pub end: Option<Timestamp>,
    /// The entry was closed at its deadline, not by a leave event: it needs a
    /// look.
    pub auto_closed: bool,
}

#[derive(Debug, Clone, Copy)]
enum State {
    Outside,
    /// Came in at `.0`; the entry starts once the delay is over.
    Arriving(Timestamp),
    /// An entry that started at `.0` is running.
    Inside(Timestamp),
    /// The entry that started at `.0` went out at `.1`; it ends once the grace
    /// is over.
    Leaving(Timestamp, Timestamp),
}

struct Machine<'r> {
    rules: &'r Rules,
    state: State,
    out: Vec<Derived>,
}

impl Machine<'_> {
    fn emit(&mut self, start: Timestamp, end: Timestamp, auto_closed: bool) {
        self.out.push(Derived {
            start,
            end: Some(end),
            auto_closed,
        });
    }

    /// Lets time run to `t`: applies every rule whose time has come.
    fn advance(&mut self, t: Timestamp) {
        loop {
            self.state = match self.state {
                State::Arriving(t0) if plus(t0, self.rules.enter_delay) <= t => State::Inside(t0),
                State::Inside(s) => {
                    let deadline = self.rules.deadline(s);
                    if deadline > t {
                        return;
                    }
                    self.emit(s, deadline, true);
                    State::Outside
                }
                State::Leaving(s, l) => {
                    let deadline = self.rules.deadline(s);
                    if deadline <= l {
                        self.emit(s, deadline, true);
                    } else if deadline <= t || plus(l, self.rules.leave_grace) <= t {
                        // Out before the deadline, and either the grace is over
                        // or the deadline has passed (the entry could not go on
                        // past it anyway): it ended when the person went out.
                        self.emit(s, l, false);
                    } else {
                        return;
                    }
                    State::Outside
                }
                State::Outside | State::Arriving(_) => return,
            };
        }
    }

    fn apply(&mut self, ev: Ev) {
        self.state = match (self.state, ev.kind) {
            (State::Outside, Kind::Enter) => State::Arriving(ev.at),
            // Drove past.
            (State::Arriving(_), Kind::Leave) => State::Outside,
            (State::Inside(s), Kind::Leave) => State::Leaving(s, ev.at),
            // Back within the grace: the same entry goes on.
            (State::Leaving(s, _), Kind::Enter) => State::Inside(s),
            // A second enter, or a leave without an enter.
            (state, _) => state,
        };
    }
}

/// The entries `events` stand for at `now`, oldest first. At most the last
/// one is open.
///
/// The order of `events` does not matter, and neither do exact copies. Times
/// count in whole seconds (the stored form), and events after `now` are left
/// out until their time has come. An entry never has zero length: the end of
/// a closed entry is always after its start.
pub fn derive(events: &[Ev], rules: &Rules, now: Timestamp) -> Vec<Derived> {
    let now = whole_seconds(now);
    let mut events: Vec<Ev> = events
        .iter()
        .map(|ev| Ev {
            at: whole_seconds(ev.at),
            kind: ev.kind,
        })
        .filter(|ev| ev.at <= now)
        .collect();
    // By time; at the same second a leave comes first (out and straight back
    // in continues the entry).
    events.sort_by_key(|ev| (ev.at, ev.kind == Kind::Enter));

    let mut machine = Machine {
        rules,
        state: State::Outside,
        out: Vec::new(),
    };
    for ev in events {
        machine.advance(ev.at);
        machine.apply(ev);
    }
    machine.advance(now);
    if let State::Inside(start) | State::Leaving(start, _) = machine.state {
        machine.out.push(Derived {
            start,
            end: None,
            auto_closed: false,
        });
    }
    // Whole seconds and leave-before-enter rule out a zero-length entry; this
    // keeps it so even for rules no zone can have (a zero `max_open`).
    machine
        .out
        .retain(|d| d.end.is_none_or(|end| end > d.start));
    machine.out
}

/// `t` rounded down to the whole second, as [`crate::db::ts`] stores it.
pub(crate) fn whole_seconds(t: Timestamp) -> Timestamp {
    let floor = t.as_second() - i64::from(t.subsec_nanosecond() < 0);
    Timestamp::from_second(floor).unwrap_or(t)
}

/// `t + d`, clamped to the range of [`Timestamp`].
fn plus(t: Timestamp, d: SignedDuration) -> Timestamp {
    t.checked_add(d).unwrap_or(if d.is_negative() {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

/// The first instant of the local day after the one `t` falls on.
fn next_midnight(t: Timestamp, tz: &TimeZone) -> Timestamp {
    t.to_zoned(tz.clone())
        .date()
        .tomorrow()
        .and_then(|day| day.to_zoned(tz.clone()))
        .map_or(Timestamp::MAX, |z| z.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::DateTime;

    fn oslo() -> TimeZone {
        TimeZone::get("Europe/Oslo").unwrap()
    }

    /// A local time in Oslo, e.g. `2026-12-10T08:00` (a Thursday, CET).
    fn t(local: &str) -> Timestamp {
        local
            .parse::<DateTime>()
            .unwrap()
            .to_zoned(oslo())
            .unwrap()
            .timestamp()
    }

    fn utc(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn e(local: &str) -> Ev {
        Ev {
            at: t(local),
            kind: Kind::Enter,
        }
    }

    fn l(local: &str) -> Ev {
        Ev {
            at: t(local),
            kind: Kind::Leave,
        }
    }

    fn closed(start: &str, end: &str) -> Derived {
        Derived {
            start: t(start),
            end: Some(t(end)),
            auto_closed: false,
        }
    }

    fn auto(start: &str, end: &str) -> Derived {
        Derived {
            start: t(start),
            end: Some(t(end)),
            auto_closed: true,
        }
    }

    fn open(start: &str) -> Derived {
        Derived {
            start: t(start),
            end: None,
            auto_closed: false,
        }
    }

    fn run(events: &[Ev], now: &str) -> Vec<Derived> {
        derive(events, &Rules::standard(oslo()), t(now))
    }

    fn run_with(events: &[Ev], rules: &Rules, now: &str) -> Vec<Derived> {
        derive(events, rules, t(now))
    }

    const D: &str = "2026-12-10T";
    const NEXT: &str = "2026-12-11T";

    fn d(hm: &str) -> String {
        format!("{D}{hm}")
    }

    fn n(hm: &str) -> String {
        format!("{NEXT}{hm}")
    }

    #[test]
    fn standard_rules() {
        let r = Rules::standard(oslo());
        assert_eq!(r.enter_delay, SignedDuration::from_secs(180));
        assert_eq!(r.leave_grace, SignedDuration::from_secs(600));
        assert_eq!(r.max_open, SignedDuration::from_hours(12));
        assert!(r.close_at_midnight);
    }

    #[test]
    fn kind_text_round_trips() {
        for k in [Kind::Enter, Kind::Leave] {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        assert_eq!(Kind::parse("Enter"), None);
        assert_eq!(Kind::parse(""), None);
    }

    #[test]
    fn no_events_no_entries() {
        assert_eq!(run(&[], &d("12:00")), vec![]);
    }

    #[test]
    fn enter_then_leave_gives_one_entry() {
        let got = run(&[e(&d("08:00")), l(&d("16:00"))], &d("16:11"));
        assert_eq!(got, vec![closed(&d("08:00"), &d("16:00"))]);
    }

    #[test]
    fn end_time_is_leave_time_not_grace_end() {
        let got = run(&[e(&d("08:00")), l(&d("16:00"))], &d("16:11"));
        assert_eq!(got[0].end, Some(t(&d("16:00"))));
        assert_ne!(got[0].end, Some(t(&d("16:10"))));
    }

    #[test]
    fn still_in_grace_stays_open() {
        let got = run(&[e(&d("08:00")), l(&d("16:00"))], &d("16:05"));
        assert_eq!(got, vec![open(&d("08:00"))]);
    }

    #[test]
    fn grace_ends_exactly_at_ten_minutes() {
        let evs = [e(&d("08:00")), l(&d("16:00"))];
        assert_eq!(run(&evs, "2026-12-10T16:09:59"), vec![open(&d("08:00"))]);
        assert_eq!(
            run(&evs, &d("16:10")),
            vec![closed(&d("08:00"), &d("16:00"))]
        );
    }

    #[test]
    fn drive_by_under_three_minutes_logs_nothing() {
        let got = run(&[e(&d("08:00")), l(&d("08:02"))], &d("09:00"));
        assert_eq!(got, vec![]);
        // One second short of the delay is still driving past.
        let got = run(&[e(&d("08:00")), l("2026-12-10T08:02:59")], &d("09:00"));
        assert_eq!(got, vec![]);
    }

    #[test]
    fn exactly_three_minutes_starts() {
        let got = run(&[e(&d("08:00")), l(&d("08:03"))], &d("08:20"));
        assert_eq!(got, vec![closed(&d("08:00"), &d("08:03"))]);
    }

    #[test]
    fn inside_before_the_delay_is_not_yet_an_entry() {
        assert_eq!(run(&[e(&d("08:00"))], "2026-12-10T08:02:59"), vec![]);
        assert_eq!(run(&[e(&d("08:00"))], &d("08:03")), vec![open(&d("08:00"))]);
    }

    #[test]
    fn flapping_at_edge_keeps_one_entry() {
        let evs = [
            e(&d("08:00")),
            l(&d("08:20")),
            e(&d("08:24")),
            l(&d("08:30")),
            e(&d("08:33")),
            l(&d("16:00")),
        ];
        assert_eq!(
            run(&evs, &d("17:00")),
            vec![closed(&d("08:00"), &d("16:00"))]
        );
    }

    #[test]
    fn flapping_many_times_in_a_minute_keeps_one_entry() {
        let mut evs = vec![e(&d("08:00"))];
        for s in (10..60).step_by(10) {
            evs.push(l(&format!("{D}12:00:{s:02}")));
            evs.push(e(&format!("{D}12:00:{:02}", s + 5)));
        }
        evs.push(l(&d("16:00")));
        assert_eq!(
            run(&evs, &d("17:00")),
            vec![closed(&d("08:00"), &d("16:00"))]
        );
    }

    #[test]
    fn out_longer_than_grace_splits() {
        let evs = [
            e(&d("08:00")),
            l(&d("11:00")),
            e(&d("11:30")),
            l(&d("15:00")),
        ];
        assert_eq!(
            run(&evs, &d("16:00")),
            vec![
                closed(&d("08:00"), &d("11:00")),
                closed(&d("11:30"), &d("15:00"))
            ]
        );
    }

    #[test]
    fn back_exactly_at_grace_end_splits() {
        let evs = [
            e(&d("08:00")),
            l(&d("11:00")),
            e(&d("11:10")),
            l(&d("15:00")),
        ];
        assert_eq!(
            run(&evs, &d("16:00")),
            vec![
                closed(&d("08:00"), &d("11:00")),
                closed(&d("11:10"), &d("15:00"))
            ]
        );
    }

    #[test]
    fn back_one_second_before_grace_end_continues() {
        let evs = [
            e(&d("08:00")),
            l(&d("11:00")),
            e("2026-12-10T11:09:59"),
            l(&d("15:00")),
        ];
        assert_eq!(
            run(&evs, &d("16:00")),
            vec![closed(&d("08:00"), &d("15:00"))]
        );
    }

    #[test]
    fn no_leave_closes_at_midnight() {
        let got = run(&[e(&d("14:00"))], &n("01:00"));
        assert_eq!(got, vec![auto(&d("14:00"), &n("00:00"))]);
    }

    #[test]
    fn no_leave_closes_after_max_hours() {
        let got = run(&[e(&d("08:00"))], &d("21:00"));
        assert_eq!(got, vec![auto(&d("08:00"), &d("20:00"))]);
    }

    #[test]
    fn open_until_the_deadline() {
        assert_eq!(
            run(&[e(&d("08:00"))], "2026-12-10T19:59:59"),
            vec![open(&d("08:00"))]
        );
        assert_eq!(
            run(&[e(&d("08:00"))], &d("20:00")),
            vec![auto(&d("08:00"), &d("20:00"))]
        );
    }

    #[test]
    fn max_hours_without_midnight_rule() {
        let mut rules = Rules::standard(oslo());
        rules.close_at_midnight = false;
        let got = run_with(&[e(&d("20:00"))], &rules, &n("09:00"));
        assert_eq!(got, vec![auto(&d("20:00"), &n("08:00"))]);
    }

    #[test]
    fn next_day_enter_starts_new_entry() {
        let got = run(&[e(&d("08:00")), e(&n("08:05"))], &n("09:00"));
        assert_eq!(got, vec![auto(&d("08:00"), &d("20:00")), open(&n("08:05"))]);
    }

    #[test]
    fn late_leave_after_auto_close_corrects_the_end() {
        // The tick at 21:00 saw no leave and closed the entry at 20:00; the
        // leave from 16:00 comes in later and the log now says 16:00.
        let before = run(&[e(&d("08:00"))], &d("21:00"));
        assert_eq!(before, vec![auto(&d("08:00"), &d("20:00"))]);
        let after = run(&[e(&d("08:00")), l(&d("16:00"))], &d("21:05"));
        assert_eq!(after, vec![closed(&d("08:00"), &d("16:00"))]);
    }

    #[test]
    fn leave_before_enter_in_input_order() {
        let sorted = run(&[e(&d("08:00")), l(&d("16:00"))], &d("17:00"));
        let reversed = run(&[l(&d("16:00")), e(&d("08:00"))], &d("17:00"));
        assert_eq!(reversed, sorted);
        assert_eq!(reversed, vec![closed(&d("08:00"), &d("16:00"))]);
    }

    #[test]
    fn duplicate_enter_ignored() {
        let got = run(
            &[e(&d("08:00")), e(&d("09:00")), l(&d("16:00"))],
            &d("17:00"),
        );
        assert_eq!(got, vec![closed(&d("08:00"), &d("16:00"))]);
    }

    #[test]
    fn duplicate_events_change_nothing() {
        let once = [e(&d("08:00")), l(&d("16:00"))];
        let twice = [
            e(&d("08:00")),
            e(&d("08:00")),
            l(&d("16:00")),
            l(&d("16:00")),
        ];
        assert_eq!(run(&twice, &d("17:00")), run(&once, &d("17:00")));
    }

    #[test]
    fn leave_without_enter_ignored() {
        let got = run(
            &[l(&d("07:00")), e(&d("08:00")), l(&d("16:00"))],
            &d("17:00"),
        );
        assert_eq!(got, vec![closed(&d("08:00"), &d("16:00"))]);
        assert_eq!(run(&[l(&d("07:00"))], &d("17:00")), vec![]);
    }

    #[test]
    fn leave_and_enter_in_the_same_second_continue() {
        // Leave sorts before enter at the same time: out and straight back in.
        let got = run(
            &[
                e(&d("08:00")),
                e(&d("12:00")),
                l(&d("12:00")),
                l(&d("16:00")),
            ],
            &d("17:00"),
        );
        assert_eq!(got, vec![closed(&d("08:00"), &d("16:00"))]);
    }

    #[test]
    fn events_after_now_wait_for_their_time() {
        let evs = [e(&d("08:00")), l(&d("16:00"))];
        assert_eq!(run(&evs, &d("12:00")), vec![open(&d("08:00"))]);
        assert_eq!(run(&[e(&d("13:00"))], &d("12:00")), vec![]);
    }

    #[test]
    fn enter_delay_zero_starts_at_once() {
        let mut rules = Rules::standard(oslo());
        rules.enter_delay = SignedDuration::ZERO;
        assert_eq!(
            run_with(&[e(&d("08:00"))], &rules, &d("08:00")),
            vec![open(&d("08:00"))]
        );
    }

    #[test]
    fn leave_grace_zero_closes_at_once() {
        let mut rules = Rules::standard(oslo());
        rules.leave_grace = SignedDuration::ZERO;
        let evs = [
            e(&d("08:00")),
            l(&d("12:00")),
            e(&d("12:01")),
            l(&d("16:00")),
        ];
        assert_eq!(
            run_with(&evs, &rules, &d("16:00")),
            vec![
                closed(&d("08:00"), &d("12:00")),
                closed(&d("12:01"), &d("16:00"))
            ]
        );
    }

    #[test]
    fn deadline_during_grace_ends_at_the_leave() {
        // Out at 19:55, the 12 hours run out at 20:00 while the grace still
        // runs: the entry ended when the person went out, not for review.
        let got = run(&[e(&d("08:00")), l(&d("19:55"))], &d("20:01"));
        assert_eq!(got, vec![closed(&d("08:00"), &d("19:55"))]);
    }

    #[test]
    fn out_before_midnight_and_back_after_starts_new_entry() {
        let evs = [
            e(&d("16:00")),
            l(&d("23:55")),
            e(&n("00:02")),
            l(&n("00:30")),
        ];
        assert_eq!(
            run(&evs, &n("01:00")),
            vec![
                closed(&d("16:00"), &d("23:55")),
                closed(&n("00:02"), &n("00:30"))
            ]
        );
    }

    #[test]
    fn enter_at_midnight_after_auto_close_starts_new_entry() {
        let got = run(&[e(&d("14:00")), e(&n("00:00"))], &n("01:00"));
        assert_eq!(got, vec![auto(&d("14:00"), &n("00:00")), open(&n("00:00"))]);
    }

    #[test]
    fn arriving_just_before_midnight_closes_at_midnight() {
        let got = run(&[e(&d("23:58"))], &n("01:00"));
        assert_eq!(got, vec![auto(&d("23:58"), &n("00:00"))]);
    }

    #[test]
    fn midnight_close_on_dst_day() {
        // 25 October 2026: Oslo goes from CEST (+2) to CET (+1) at 03:00. The
        // day has 25 hours; midnight after it is 23:00 UTC.
        let got = run(&[e("2026-10-25T14:00")], "2026-10-26T02:00");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].start, utc("2026-10-25T13:00:00Z"));
        assert_eq!(got[0].end, Some(utc("2026-10-25T23:00:00Z")));
        assert!(got[0].auto_closed);
        assert_eq!(
            got[0].end.unwrap().duration_since(got[0].start),
            SignedDuration::from_hours(10)
        );
    }

    #[test]
    fn midnight_close_on_spring_dst_day() {
        // 29 March 2026: Oslo goes from CET (+1) to CEST (+2) at 02:00.
        let got = run(&[e("2026-03-29T14:00")], "2026-03-30T02:00");
        assert_eq!(got[0].start, utc("2026-03-29T12:00:00Z"));
        assert_eq!(got[0].end, Some(utc("2026-03-29T22:00:00Z")));
        assert!(got[0].auto_closed);
    }

    #[test]
    fn midnight_close_before_the_spring_night() {
        // In on 28 March (CET), no leave: closed at 00:00 CET, before the
        // clocks go forward.
        let got = run(&[e("2026-03-28T20:00")], "2026-03-29T12:00");
        assert_eq!(
            got,
            vec![Derived {
                start: utc("2026-03-28T19:00:00Z"),
                end: Some(utc("2026-03-28T23:00:00Z")),
                auto_closed: true,
            }]
        );
    }

    #[test]
    fn max_hours_are_real_hours_over_the_autumn_night() {
        // In 22:00 CEST, no leave, no midnight rule: 12 real hours later the
        // clock shows 09:00 CET (11 hours on the clock).
        let mut rules = Rules::standard(oslo());
        rules.close_at_midnight = false;
        let got = run_with(&[e("2026-10-24T22:00")], &rules, "2026-10-25T12:00");
        assert_eq!(got[0].start, utc("2026-10-24T20:00:00Z"));
        assert_eq!(got[0].end, Some(utc("2026-10-25T08:00:00Z")));
        assert_eq!(got[0].end, Some(t("2026-10-25T09:00")));
        assert!(got[0].auto_closed);
    }

    #[test]
    fn night_shift_over_the_spring_night_keeps_real_length() {
        // In 22:00 CET, out 06:00 CEST: 7 real hours, 8 on the clock.
        let mut rules = Rules::standard(oslo());
        rules.close_at_midnight = false;
        let got = run_with(
            &[e("2026-03-28T22:00"), l("2026-03-29T06:00")],
            &rules,
            "2026-03-29T07:00",
        );
        assert_eq!(
            got,
            vec![Derived {
                start: utc("2026-03-28T21:00:00Z"),
                end: Some(utc("2026-03-29T04:00:00Z")),
                auto_closed: false,
            }]
        );
    }

    #[test]
    fn sub_second_events_never_give_zero_length_entry() {
        // Ledger rule: a closed entry ends strictly after it starts. Times
        // count in whole seconds, so an enter and a leave within one second
        // can never become a zero-length entry.
        let mut rules = Rules::standard(oslo());
        rules.enter_delay = SignedDuration::ZERO;
        rules.leave_grace = SignedDuration::ZERO;
        let base = utc("2026-12-10T07:00:00Z");
        let evs = [
            Ev {
                at: base + SignedDuration::from_millis(200),
                kind: Kind::Enter,
            },
            Ev {
                at: base + SignedDuration::from_millis(900),
                kind: Kind::Leave,
            },
        ];
        let got = derive(&evs, &rules, base + SignedDuration::from_secs(60));
        for entry in &got {
            if let Some(end) = entry.end {
                assert!(end > entry.start, "{entry:?}");
            }
            assert_eq!(entry.start.subsec_nanosecond(), 0);
        }
    }

    #[test]
    fn deadline_is_the_earlier_of_max_hours_and_midnight() {
        let r = Rules::standard(oslo());
        assert_eq!(r.deadline(t(&d("08:00"))), t(&d("20:00")));
        assert_eq!(r.deadline(t(&d("14:00"))), t(&n("00:00")));
        // Starting at midnight: the next midnight is a full day away.
        assert_eq!(r.deadline(t(&d("00:00"))), t(&d("12:00")));
    }

    #[test]
    fn whole_seconds_round_down() {
        assert_eq!(
            whole_seconds(utc("2026-12-10T07:00:00.999Z")),
            utc("2026-12-10T07:00:00Z")
        );
        assert_eq!(
            whole_seconds(utc("1969-12-31T23:59:59.5Z")),
            utc("1969-12-31T23:59:59Z")
        );
    }

    // Property-style checks over generated logs (a small seeded generator, so
    // a failure repeats).

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            from[self.below(from.len())]
        }

        fn shuffle<T>(&mut self, v: &mut [T]) {
            for i in (1..v.len()).rev() {
                v.swap(i, self.below(i + 1));
            }
        }
    }

    /// Gaps near the interesting edges: the delay, the grace, the deadline.
    const GAPS_S: &[i64] = &[
        0, 1, 59, 179, 180, 181, 300, 599, 600, 601, 1800, 3600, 14_400, 43_199, 43_200, 43_201,
        86_400,
    ];

    fn case(rng: &mut Rng) -> (Vec<Ev>, Rules, Timestamp) {
        let mut rules = Rules::standard(oslo());
        rules.enter_delay = SignedDuration::from_secs(rng.pick(&[0, 180, 3600]));
        rules.leave_grace = SignedDuration::from_secs(rng.pick(&[0, 600, 7200]));
        rules.max_open = SignedDuration::from_hours(rng.pick(&[1, 12, 24]));
        rules.close_at_midnight = rng.pick(&[true, false]);
        // Around the autumn night, so midnight and the clock change both count.
        let mut at = utc("2026-10-24T04:00:00Z");
        let mut evs = Vec::new();
        for _ in 0..rng.below(30) {
            at += SignedDuration::from_secs(rng.pick(GAPS_S));
            let kind = rng.pick(&[Kind::Enter, Kind::Leave]);
            evs.push(Ev { at, kind });
        }
        let now = at + SignedDuration::from_secs(rng.pick(&[0, 300, 600, 3600, 86_400]));
        (evs, rules, now)
    }

    fn check_invariants(evs: &[Ev], rules: &Rules, now: Timestamp, out: &[Derived]) {
        for (i, entry) in out.iter().enumerate() {
            let ctx = || format!("entry {i} of {out:?}\nevents {evs:?}\nrules {rules:?}");
            assert!(entry.start <= now, "{}", ctx());
            assert!(
                evs.iter()
                    .any(|ev| ev.kind == Kind::Enter && ev.at == entry.start),
                "starts at an enter: {}",
                ctx()
            );
            let deadline = rules.deadline(entry.start);
            match entry.end {
                Some(end) => {
                    assert!(end > entry.start, "no zero length: {}", ctx());
                    assert!(end <= deadline, "within the deadline: {}", ctx());
                    assert!(end <= now, "{}", ctx());
                    if entry.auto_closed {
                        assert_eq!(end, deadline, "{}", ctx());
                    }
                }
                None => {
                    assert_eq!(i, out.len() - 1, "only the last is open: {}", ctx());
                    assert!(!entry.auto_closed, "{}", ctx());
                    assert!(deadline > now, "open only before the deadline: {}", ctx());
                }
            }
            if let Some(next) = out.get(i + 1) {
                let end = entry.end.expect("an entry before another is closed");
                assert!(end <= next.start, "no overlap: {}", ctx());
            }
        }
    }

    #[test]
    fn property_order_and_copies_do_not_matter() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..3000 {
            let (evs, rules, now) = case(&mut rng);
            let want = derive(&evs, &rules, now);
            check_invariants(&evs, &rules, now, &want);

            let mut shuffled = evs.clone();
            rng.shuffle(&mut shuffled);
            assert_eq!(
                derive(&shuffled, &rules, now),
                want,
                "shuffled {shuffled:?}"
            );

            let mut doubled = evs.clone();
            for _ in 0..rng.below(4) {
                if !evs.is_empty() {
                    doubled.push(rng.pick(&evs));
                }
            }
            rng.shuffle(&mut doubled);
            assert_eq!(derive(&doubled, &rules, now), want, "doubled {doubled:?}");
        }
    }

    #[test]
    fn property_closed_entries_stay_closed_as_time_goes_on() {
        // Once an entry is closed, a later "now" with the same log never
        // changes it: the ticker only ever adds or ends entries.
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for _ in 0..2000 {
            let (evs, rules, now) = case(&mut rng);
            let early = derive(&evs, &rules, now);
            let later_now = now + SignedDuration::from_secs(rng.pick(GAPS_S));
            let later = derive(&evs, &rules, later_now);
            for (i, entry) in early.iter().enumerate() {
                if entry.end.is_some() {
                    assert_eq!(later.get(i), Some(entry), "{evs:?} {early:?} {later:?}");
                } else {
                    assert_eq!(later.get(i).map(|d| d.start), Some(entry.start));
                }
            }
        }
    }
}
