//! Who may see and change whose data.
//!
//! - A person sees and changes their own time ([`Mode::Own`]).
//! - An administrator of the organisation (the kit's admin role, and a
//!   member of it) sees and changes everyone's time in the organisation
//!   ([`Mode::Other`]) when the organisation allows it (`admin_sees_all`);
//!   otherwise an administrator is a member like any other. What an
//!   administrator changes in another person's time is marked for that
//!   person to approve (`crate::review`).
//! - Anyone else's data is "not found" (404), never "forbidden" (403), so
//!   that nobody can tell that another person's entry exists.
//! - A viewer (the kit's read-only role) reads and never writes, also their
//!   own data: a change is "forbidden" (403).

use rusqlite::{Connection, OptionalExtension, params};
use vole_kit::auth::CurrentUser;
use vole_kit::http::ApiError;

use crate::org::{self, Org};

/// What the viewer wants to do with the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    View,
    Edit,
}

/// Whose data it is, seen from the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The viewer's own data.
    Own,
    /// Another person's data, which an administrator may see and change.
    Other,
}

/// Whether `viewer` may do `want` with the data of `subject_user` in `org`.
/// Data the viewer may not see is [`ApiError::NotFound`]; a change by a
/// viewer who may only read is [`ApiError::Forbidden`].
pub fn check(
    conn: &Connection,
    viewer: &CurrentUser,
    org: &Org,
    subject_user: i64,
    want: Want,
) -> Result<Mode, ApiError> {
    let mode = if viewer.id == subject_user {
        Mode::Own
    } else if sees_others(conn, viewer, org).map_err(ApiError::internal)? {
        Mode::Other
    } else {
        return Err(ApiError::NotFound);
    };
    if want == Want::Edit {
        require_write(viewer)?;
    }
    Ok(mode)
}

/// Whether `viewer` sees other people's time: an administrator who is a
/// member of `org`, when the organisation allows it.
pub fn sees_others(conn: &Connection, viewer: &CurrentUser, org: &Org) -> rusqlite::Result<bool> {
    if !(viewer.is_admin() && org.admin_sees_all) {
        return Ok(false);
    }
    Ok(org::ensure_member(conn, viewer.id)?.org_id == org.id)
}

/// [`ApiError::Forbidden`] for a viewer, who may only read.
pub fn require_write(viewer: &CurrentUser) -> Result<(), ApiError> {
    viewer.require_editor()
}

/// One person in the person picker.
pub struct PersonChoice {
    pub id: i64,
    pub name: String,
    pub selected: bool,
}

/// The person picker an administrator sees on the time pages.
pub struct Picker {
    pub people: Vec<PersonChoice>,
}

/// Whose time a page shows.
pub struct Shown {
    pub user_id: i64,
    pub mode: Mode,
    /// The person's name when it is not the viewer; empty for the viewer.
    pub other_name: String,
    /// For a viewer who sees others; `None` for everyone else.
    pub picker: Option<Picker>,
}

impl Shown {
    /// Whether another person's time is shown.
    pub fn is_other(&self) -> bool {
        self.mode == Mode::Other
    }

    /// `user=<id>` after `sep` (`?` or `&`) for links that stay on another
    /// person's pages; empty for the viewer's own.
    pub fn query(&self, sep: char) -> String {
        user_query(self.user_id, self.mode, sep)
    }
}

/// `user=<id>` after `sep` for another person's pages; empty for one's own.
pub fn user_query(user_id: i64, mode: Mode, sep: char) -> String {
    match mode {
        Mode::Own => String::new(),
        Mode::Other => format!("{sep}user={user_id}"),
    }
}

/// The person whose pages are shown: `asked` (the `?user=` value) when the
/// viewer may see that person, else the viewer. `None` ("not found") when
/// the viewer may not see them, when there is no such person in the
/// organisation, or when the value is not a number (never a quiet fallback
/// to the viewer).
pub fn shown(
    conn: &Connection,
    viewer: &CurrentUser,
    org: &Org,
    asked: Option<&str>,
) -> rusqlite::Result<Option<Shown>> {
    let asked = asked.map(str::trim).filter(|s| !s.is_empty());
    let user_id = match asked {
        None => viewer.id,
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) => id,
            Err(_) => return Ok(None),
        },
    };
    let mode = if user_id == viewer.id {
        Mode::Own
    } else if sees_others(conn, viewer, org)? {
        Mode::Other
    } else {
        return Ok(None);
    };
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM users WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let member = org::ensure_member(conn, user_id)?;
    if member.org_id != org.id {
        return Ok(None);
    }
    let picker = if sees_others(conn, viewer, org)? {
        org::ensure_members(conn)?;
        let mut members = org::members(conn, org.id)?;
        // A person whose user is no longer active stays pickable while shown.
        if !members.iter().any(|m| m.user_id == user_id) {
            members.push(member.clone());
        }
        Some(Picker {
            people: members
                .into_iter()
                .map(|m| PersonChoice {
                    selected: m.user_id == user_id,
                    id: m.user_id,
                    name: m.display_name,
                })
                .collect(),
        })
    } else {
        None
    };
    Ok(Some(Shown {
        user_id,
        mode,
        other_name: match mode {
            Mode::Own => String::new(),
            Mode::Other => member.display_name,
        },
        picker,
    }))
}
