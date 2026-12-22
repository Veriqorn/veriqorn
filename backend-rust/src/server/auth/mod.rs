//! Who is calling, and what they may do.
//!
//! Handlers state their requirement in the argument list:
//!
//! * [`CurrentUser`]: any signed-in account or API key;
//! * [`AdminUser`]: a platform administrator;
//! * [`SessionOnly`], after one of the others: a signed-in account, but no API
//!   key. Every route whose effect outlives the key or that shows a secret needs
//!   it;
//! * [`ProjectViewer`], [`ProjectMaintainer`]: at least that role in the project
//!   named by the `{projectId}` path parameter. Platform administrators pass
//!   every project check. An archived project is refused.
//!
//! [`project::grant`] is for the few routes whose rule depends on the request.
//!
//! These checks run before the handler reads the body. A role can be withdrawn
//! after that, so a write checks it again in its transaction, with
//! [`project::confirm`] or [`confirm_admin`].

mod extract;
pub mod password;
pub mod project;
pub mod session;

pub use extract::{AdminUser, ProjectMaintainer, ProjectViewer, SessionOnly, admin_required};
pub use session::CurrentUser;

use crate::{accounts, server::error::HttpError};
use tokio_postgres::Transaction;

/// Repeats the check of [`AdminUser`] in the transaction of a write. The role
/// cannot be withdrawn before the transaction ends.
pub async fn confirm_admin(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
) -> Result<(), HttpError> {
    if accounts::lock_admin(transaction, user.id).await? {
        Ok(())
    } else {
        Err(admin_required())
    }
}
