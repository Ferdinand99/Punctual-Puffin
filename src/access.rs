//! Who may see and change whose data.
//!
//! For now everyone sees and changes only their own time. Anything else is
//! "not found" (404), never "forbidden" (403), so that nobody can tell that
//! another person's entry exists. Task 8 widens this for administrators.

use vole_kit::auth::CurrentUser;
use vole_kit::http::ApiError;

use crate::org::Org;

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
    /// Another person's data (an administrator; not granted yet).
    Other,
}

/// Whether `viewer` may do `want` with the data of `subject_user` in `org`:
/// their own data is [`Mode::Own`]; anything else is [`ApiError::NotFound`].
pub fn check(
    viewer: &CurrentUser,
    _org: &Org,
    subject_user: i64,
    _want: Want,
) -> Result<Mode, ApiError> {
    if viewer.id == subject_user {
        Ok(Mode::Own)
    } else {
        Err(ApiError::NotFound)
    }
}
