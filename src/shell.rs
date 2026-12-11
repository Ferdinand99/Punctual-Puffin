//! Puffin's touches on the kit's side menu, served in place of three of the
//! kit's files.
//!
//! vole-kit's design system (`/static/style.css`, and `/static/shell.css` and
//! `/static/shell.js` for the side menu) paints the family's colour and has no
//! setting for a product's own. The kit serves its files before the product's,
//! so these routes answer the same paths with the kit's file followed by
//! Puffin's addition:
//!
//! - `style.css` and `shell.css` get `static/puffin-brand.css`: the brand
//!   tokens in the puffin's red-orange (the way Faithful Ferret paints its
//!   admin pages turquoise), and the count beside a side-menu entry.
//! - `shell.js` gets `static/puffin-shell.js`, which shows how many things
//!   need a look beside "Needs a look" (from `/review/count`).
//!
//! The answer is the kit's bytes plus Puffin's, so its `ETag` is made from
//! both files' hashes. A browser asks every time and gets `304` when nothing
//! changed, so a new release is never shown with the old colours.

use std::sync::OnceLock;

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use vole_kit::http::assets::kit_file;

/// One of the kit's files with Puffin's addition, and the tag of the whole.
struct Joined {
    body: Vec<u8>,
    etag: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The kit's `name` followed by Puffin's `addition`; `None` if either is
/// missing.
fn join(name: &str, addition: &str) -> Option<Joined> {
    let kit = kit_file(name)?;
    let own = crate::product::static_file(addition)?;
    let mut body = kit.data.into_owned();
    body.extend_from_slice(b"\n");
    body.extend_from_slice(&own.data);
    let etag = format!("\"{}{}\"", hex(&kit.sha256[..8]), hex(&own.sha256[..8]));
    Some(Joined { body, etag })
}

fn respond(
    cell: &'static OnceLock<Option<Joined>>,
    name: &str,
    addition: &str,
    content_type: &'static str,
    headers: &HeaderMap,
) -> Response {
    let Some(file) = cell.get_or_init(|| join(name, addition)).as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == file.etag));
    let mut response = if not_modified {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, content_type)], file.body.clone()).into_response()
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&file.etag) {
        h.insert(header::ETAG, v);
    }
    response
}

static STYLE: OnceLock<Option<Joined>> = OnceLock::new();
static SHELL_CSS: OnceLock<Option<Joined>> = OnceLock::new();
static SHELL_JS: OnceLock<Option<Joined>> = OnceLock::new();

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";

/// `GET /static/style.css`, `/static/shell.css` and `/static/shell.js`, with
/// Puffin's additions. Public, like the rest of `/static/`.
pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/static/style.css",
            get(|h: HeaderMap| async move {
                respond(&STYLE, "style.css", "puffin-brand.css", CSS, &h)
            }),
        )
        .route(
            "/static/shell.css",
            get(|h: HeaderMap| async move {
                respond(&SHELL_CSS, "shell.css", "puffin-brand.css", CSS, &h)
            }),
        )
        .route(
            "/static/shell.js",
            get(|h: HeaderMap| async move {
                respond(&SHELL_JS, "shell.js", "puffin-shell.js", JS, &h)
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_joined_file_has_both_parts() {
        for (name, addition) in [
            ("style.css", "puffin-brand.css"),
            ("shell.css", "puffin-brand.css"),
            ("shell.js", "puffin-shell.js"),
        ] {
            let joined = join(name, addition).expect(name);
            let kit = kit_file(name).unwrap();
            let own = crate::product::static_file(addition).unwrap();
            assert!(joined.body.starts_with(&kit.data), "{name}");
            assert!(joined.body.ends_with(&own.data), "{name}");
        }
    }
}
