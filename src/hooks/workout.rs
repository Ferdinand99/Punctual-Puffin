//! `POST /api/hooks/workout`: workouts from Garmin (through Home Assistant),
//! the Health app or another program.
//!
//! ```text
//! Authorization: Bearer pfh_…            (a workout key)
//! Content-Type: application/json         (at most 32 KiB)
//! {"source": "garmin" | "health" | "other",
//!  "workouts": [{"external_id": "<optional, ≤ 100>",
//!                "start": "<RFC 3339 with offset>",
//!                "duration_s": 2716 | "end": "<RFC 3339>",
//!                "type": "running", "name": "<optional, ≤ 200>"}, …]}
//! ```
//!
//! At most 50 workouts per request. A single workout object without
//! `workouts` is taken too; `source` is `other` when it is left out. Only the
//! fields above are read; anything else (coordinates, heart rate, a route)
//! is ignored and never stored. A decimal `duration_s` is rounded to whole
//! seconds; it must be 60 to 86400.
//!
//! Answers: `200 {"results": [{"status": "created", "entry_id": 12}, …]}`,
//! one result per workout in the order sent (statuses: `created`,
//! `updated`, `unchanged`, `kept_edited`, `dismissed`, `possible_duplicate`,
//! `too_old`, `in_future`, `invalid`), so one bad workout does not stop the
//! others; `409 no_workout_project`; `401 unauthorized`; `403 read_only`
//! (the key's person is a viewer); `400 bad_request`;
//! `415 unsupported_media_type`; `429` with `Retry-After`.

use std::time::Instant;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use vole_kit::auth::guard::PeerAddr;
use vole_kit::auth::{session, tokens};
use vole_kit::http::ratelimit::{Rate, too_many_requests};

use super::ha::{FAIL_RATE, error, is_json, read_only};
use super::keys::{self, HookKind};
use crate::Puffin;
use crate::org;
use crate::workouts::{self, IntakeError, IntakeStatus, Origin, WorkoutIn};

/// The largest body read, in bytes.
pub const MAX_BODY: usize = 32 * 1024;
/// The most workouts in one request.
pub const MAX_WORKOUTS: usize = 50;
/// Requests per key.
pub const KEY_RATE: Rate = Rate::per_minute(60);

fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "bad_request", message)
}

/// The key's id and person for a working workout key in `headers`, and
/// whether the person may write; or the answer: `401`, or `429` once the
/// address has failed too often. As for
/// the zone webhook, the key is looked up before the per-address failure
/// budget is checked, so a working key is never locked out by others'
/// failures behind the same address.
async fn authenticate(
    p: &Puffin,
    peer: Option<std::net::SocketAddr>,
    headers: &HeaderMap,
    now: Timestamp,
) -> Result<(i64, i64, bool), Response> {
    let key = tokens::token_from_headers(headers).unwrap_or_default();
    let found = if keys::is_well_formed(&key) {
        p.core
            .with_conn(move |c| {
                Ok(match keys::authenticate(c, now, &key, HookKind::Workout)? {
                    Some((key_id, user_id)) => {
                        Some((key_id, user_id, keys::can_write(c, user_id)?))
                    }
                    None => None,
                })
            })
            .await
            .map_err(IntoResponse::into_response)?
    } else {
        None
    };
    match found {
        Some(found) => Ok(found),
        None => {
            if let Some(ip) = session::client_ip(headers, peer, session::trust_proxy())
                && let Err(wait) = p.hook_fail_budgets.take(&ip, FAIL_RATE, Instant::now())
            {
                return Err(too_many_requests(wait));
            }
            Err(error(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Send a workout key as Authorization: Bearer pfh_…",
            ))
        }
    }
}

/// An RFC 3339 time with an offset.
fn time(v: Option<&Value>) -> Option<Timestamp> {
    v?.as_str()?.trim().parse().ok()
}

/// A text field that may be left out or `null`; `Err` for another type.
fn optional_text(v: Option<&Value>) -> Result<String, ()> {
    match v {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => Err(()),
    }
}

/// One workout from the request, reading only the fields of the contract;
/// `None` when a field has the wrong type or form.
fn workout(item: &Value) -> Option<WorkoutIn> {
    let item: &Map<String, Value> = item.as_object()?;
    let external_id = match item.get("external_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Some(Value::Number(n)) if n.is_u64() || n.is_i64() => Some(n.to_string()),
        Some(_) => return None,
    };
    let start = time(item.get("start"))?;
    let duration_s = match item.get("duration_s") {
        Some(Value::Number(n)) => {
            let secs = n.as_f64()?.round();
            if !secs.is_finite() || secs.abs() > 1e12 {
                return None;
            }
            secs as i64
        }
        Some(_) => return None,
        None => {
            let end = time(item.get("end"))?;
            end.as_second() - start.as_second()
        }
    };
    let activity_type = match item.get("type") {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => return None,
    };
    let name = optional_text(item.get("name")).ok()?;
    Some(WorkoutIn {
        external_id,
        start,
        duration_s,
        activity_type,
        name,
    })
}

/// The handler of `POST /api/hooks/workout`.
pub async fn receive(
    Extension(p): Extension<Puffin>,
    PeerAddr(peer): PeerAddr,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let now = p.clock.now();
    let (key_id, user_id, writer) = match authenticate(&p, peer, &headers, now).await {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if let Err(wait) = p.hook_budgets.take(&key_id, KEY_RATE, Instant::now()) {
        return too_many_requests(wait);
    }
    if !writer {
        return read_only();
    }
    if !is_json(&headers) {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Send Content-Type: application/json.",
        );
    }
    let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
        return bad_request("The body is larger than 32 KiB.");
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return bad_request("Send a JSON object.");
    };
    let Some(object) = value.as_object() else {
        return bad_request("Send a JSON object.");
    };
    let origin = match object.get("source") {
        None | Some(Value::Null) => Origin::Other,
        Some(Value::String(s)) => match Origin::parse(s.trim()) {
            Some(origin) => origin,
            None => return bad_request("\"source\" must be \"garmin\", \"health\" or \"other\"."),
        },
        Some(_) => return bad_request("\"source\" must be a text."),
    };
    let items: Vec<Option<WorkoutIn>> = match object.get("workouts") {
        Some(Value::Array(list)) if list.len() > MAX_WORKOUTS => {
            return bad_request("Send at most 50 workouts at a time.");
        }
        Some(Value::Array(list)) => list.iter().map(workout).collect(),
        Some(_) => return bad_request("\"workouts\" must be a list."),
        None => vec![workout(&value)],
    };

    let done = p
        .core
        .with_conn(move |c| {
            let c: &rusqlite::Connection = c;
            let member = org::ensure_member(c, user_id)?;
            if workouts::project_for(c, &member)?.is_none() {
                return Ok(Err(IntakeError::NoWorkoutProject));
            }
            let mut results = Vec::with_capacity(items.len());
            for item in &items {
                let result = match item {
                    None => (IntakeStatus::Invalid, None),
                    // One workout's write is its own: an error undoes only
                    // it, and the others (saved or still to come) stand. So
                    // an unexpected error is that workout's `invalid`,
                    // never a 500 after others were saved.
                    Some(w) => match workouts::intake(c, user_id, &member, origin, w, now) {
                        Ok(result) => result,
                        Err(e) => {
                            tracing::warn!(error = %e, "a workout could not be taken in");
                            (IntakeStatus::Invalid, None)
                        }
                    },
                };
                results.push(result);
            }
            Ok(Ok(results))
        })
        .await;
    let results = match done {
        Ok(Ok(results)) => results,
        Ok(Err(_)) => {
            return error(
                StatusCode::CONFLICT,
                "no_workout_project",
                "Choose a project for workouts in Puffin (Settings → Me) first.",
            );
        }
        Err(err) => return err.into_response(),
    };
    let results: Vec<Value> = results
        .into_iter()
        .map(|(status, entry_id)| match entry_id {
            Some(id) => json!({ "status": status.as_str(), "entry_id": id }),
            None => json!({ "status": status.as_str() }),
        })
        .collect();
    Json(json!({ "results": results })).into_response()
}
