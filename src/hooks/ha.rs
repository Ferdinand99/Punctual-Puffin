//! `POST /api/hooks/ha`: Home Assistant reports that a person went into or
//! out of a zone.
//!
//! ```text
//! Authorization: Bearer pfh_…            (a zone key)
//! {"zone": "pz_…", "event": "enter" | "leave",
//!  "at": "<RFC 3339 with offset, optional>", "event_id": "<optional, ≤ 100>"}
//! ```
//!
//! Only these four fields are read; anything else in the body (coordinates,
//! for one) is ignored and never stored. Answers: `200 {"status":
//! "recorded"}` or `{"status": "duplicate"}`; `401 unauthorized`; `404
//! unknown_zone` (also for another person's zone, and a zone that is
//! switched off); `403 read_only` (the key's person is a viewer);
//! `400 bad_request`; `415 unsupported_media_type` (not
//! `Content-Type: application/json`); `409 conflict` (an event id sent before
//! with another kind or time); `422 too_old` / `in_future`; `429` with
//! `Retry-After`. A recorded event wakes the zone ticker, which makes or
//! ends the entry once the zone's delay or grace has passed.

use std::time::Instant;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;
use vole_kit::auth::guard::PeerAddr;
use vole_kit::auth::{session, tokens};
use vole_kit::http::ratelimit::{Rate, too_many_requests};
use vole_kit::http::rest::V1Error;

use super::keys::{self, HookKind};
use crate::Puffin;
use crate::zones::{self, Outcome, machine::Kind};

/// The largest body read, in bytes.
pub const MAX_BODY: usize = 4096;
/// The longest event id, in characters.
pub const MAX_EVENT_ID_CHARS: usize = 100;
/// Requests per key.
pub const KEY_RATE: Rate = Rate::per_minute(30);
/// Requests with a missing, unknown or revoked key, per client address.
pub const FAIL_RATE: Rate = Rate::per_minute(20);

/// The fields read from the body; any other field is ignored.
#[derive(Deserialize)]
struct Report {
    zone: String,
    event: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    event_id: Option<String>,
}

/// Whether the request says its body is JSON (`application/json`, with or
/// without parameters such as a charset).
pub(super) fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

pub(super) fn error(status: StatusCode, code: &'static str, message: &str) -> Response {
    V1Error::new(status, code, message).into_response()
}

/// `403 read_only`: the key's person is a viewer.
pub(super) fn read_only() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "read_only",
        "This key belongs to a viewer, who may not change time.",
    )
}

fn bad_request(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "bad_request", message)
}

/// The handler of `POST /api/hooks/ha`.
pub async fn receive(
    Extension(p): Extension<Puffin>,
    PeerAddr(peer): PeerAddr,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let now = p.clock.now();
    // Who is asking: a working zone key, or a failure counted per address.
    // The order is deliberate: the key is looked up before the per-address
    // failure budget is checked, so a working key is never locked out by
    // others' failures behind the same address (a proxy without trusted
    // forwarding headers). The lookup is one hash and one indexed read.
    let key = tokens::token_from_headers(&headers).unwrap_or_default();
    let found = if keys::is_well_formed(&key) {
        match p
            .core
            .with_conn(move |c| {
                Ok(match keys::authenticate(c, now, &key, HookKind::Zone)? {
                    Some((key_id, user_id)) => {
                        Some((key_id, user_id, keys::can_write(c, user_id)?))
                    }
                    None => None,
                })
            })
            .await
        {
            Ok(found) => found,
            Err(err) => return err.into_response(),
        }
    } else {
        None
    };
    let Some((key_id, user_id, writer)) = found else {
        if let Some(ip) = session::client_ip(&headers, peer, session::trust_proxy())
            && let Err(wait) = p.hook_fail_budgets.take(&ip, FAIL_RATE, Instant::now())
        {
            return too_many_requests(wait);
        }
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Send a zone key as Authorization: Bearer pfh_…",
        );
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
        return bad_request("The body is larger than 4 KiB.");
    };
    let Ok(report) = serde_json::from_slice::<Report>(&bytes) else {
        return bad_request("Send JSON with \"zone\" and \"event\".");
    };
    let kind = match report.event.trim() {
        "enter" => Kind::Enter,
        "leave" => Kind::Leave,
        _ => return bad_request("\"event\" must be \"enter\" or \"leave\"."),
    };
    let at = match report
        .at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => now,
        Some(s) => match s.parse::<Timestamp>() {
            Ok(at) => at,
            Err(_) => return bad_request("\"at\" must be an RFC 3339 time with an offset."),
        },
    };
    let event_id = report
        .event_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if event_id
        .as_ref()
        .is_some_and(|id| id.chars().count() > MAX_EVENT_ID_CHARS)
    {
        return bad_request("\"event_id\" can be at most 100 characters.");
    }
    let public_id = report.zone.trim().to_string();

    let recorded = p
        .core
        .with_conn(move |c| {
            let c: &rusqlite::Connection = c;
            crate::db::write(c, || {
                let Some(zone) = zones::get_by_public_id(c, user_id, &public_id)? else {
                    return Ok(None);
                };
                let outcome = zones::record_event(
                    c,
                    &zone,
                    Some(key_id),
                    kind,
                    at,
                    now,
                    event_id.as_deref(),
                )?;
                Ok(Some(outcome))
            })
        })
        .await;
    let outcome = match recorded {
        Ok(Some(outcome)) => outcome,
        Ok(None) => {
            return error(
                StatusCode::NOT_FOUND,
                "unknown_zone",
                "There is no such zone for this key.",
            );
        }
        Err(err) => return err.into_response(),
    };
    match outcome {
        Outcome::Recorded => {
            p.zone_wake.notify_one();
            Json(json!({ "status": "recorded" })).into_response()
        }
        Outcome::Duplicate => Json(json!({ "status": "duplicate" })).into_response(),
        Outcome::Conflict => error(
            StatusCode::CONFLICT,
            "conflict",
            "This event id was sent before with another event or time.",
        ),
        Outcome::TooOld => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "too_old",
            "The event is older than 7 days.",
        ),
        Outcome::InFuture => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "in_future",
            "The event is in the future.",
        ),
    }
}
