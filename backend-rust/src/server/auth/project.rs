//! Project access rules.

use super::CurrentUser;
use crate::server::{error::HttpError, state::ServerState};
use tokio_postgres::Transaction;

/// The system project. Runs without a project belong to it.
pub const DEFAULT_PROJECT_ID: &str = "default";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProjectRole {
    Viewer,
    Maintainer,
    Owner,
}

impl ProjectRole {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "viewer" => Some(Self::Viewer),
            "maintainer" => Some(Self::Maintainer),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }
}

/// What a user may do in an existing project.
pub struct ProjectGrant {
    pub project_id: String,
    pub archived: bool,
    /// The user is a platform administrator.
    pub admin: bool,
    role: Option<ProjectRole>,
}

impl ProjectGrant {
    /// Administrators own every project.
    fn new(project_id: &str, archived: bool, admin: bool, member: Option<&str>) -> Self {
        Self {
            project_id: project_id.to_owned(),
            archived,
            admin,
            role: if admin {
                Some(ProjectRole::Owner)
            } else {
                member.and_then(ProjectRole::parse)
            },
        }
    }

    pub fn allows(&self, role: ProjectRole) -> bool {
        self.role.is_some_and(|granted| granted >= role)
    }

    pub fn require(&self, role: ProjectRole) -> Result<(), HttpError> {
        if self.allows(role) {
            Ok(())
        } else {
            Err(forbidden())
        }
    }

    pub fn require_active(&self) -> Result<(), HttpError> {
        if self.archived {
            Err(archived())
        } else {
            Ok(())
        }
    }
}

pub fn not_found() -> HttpError {
    HttpError::not_found("PROJECT_NOT_FOUND", "Project not found")
}

pub fn forbidden() -> HttpError {
    HttpError::forbidden("PROJECT_FORBIDDEN", "Project access denied")
}

pub fn archived() -> HttpError {
    HttpError::bad_request("PROJECT_ARCHIVED", "Project is archived")
}

/// Keeps a project active and present while a transaction writes scoped settings
/// or delivery history that have no foreign key to the project.
pub async fn lock_active(transaction: &Transaction<'_>, project_id: &str) -> Result<(), HttpError> {
    let row = transaction
        .query_opt(
            r#"SELECT "isArchived" FROM public.project WHERE id = $1 FOR SHARE"#,
            &[&project_id],
        )
        .await?
        .ok_or_else(not_found)?;
    if row.get(0) {
        return Err(archived());
    }
    Ok(())
}

/// Reads the project and the user's role in it.
pub async fn grant(
    state: &ServerState,
    user: &CurrentUser,
    project_id: &str,
) -> Result<ProjectGrant, HttpError> {
    let project_id = project_id.trim();
    if project_id.is_empty() || project_id.contains('\0') {
        return Err(HttpError::bad_request(
            "PROJECT_VALIDATION",
            "Invalid project id",
        ));
    }
    let row = state
        .db()
        .await?
        .query_opt(
            r#"
        SELECT project."isArchived", member."projectRole"::text
        FROM public.project AS project
        LEFT JOIN public.project_membership AS member
            ON member."projectId" = project.id AND member."userId" = $2
        WHERE project.id = $1
    "#,
            &[&project_id, &user.id],
        )
        .await?
        .ok_or_else(not_found)?;
    Ok(ProjectGrant::new(
        project_id,
        row.get(0),
        user.is_admin(),
        row.get(1),
    ))
}

/// Repeats [`grant`] in the transaction of a write. The rows that hold the roles
/// stay locked, so nobody can withdraw a role before the transaction ends, and
/// two writes to one project wait for each other.
///
/// Every write takes its locks in this order: the lock of
/// [`crate::project_writes::lock_projects`] when it needs one, the account, the
/// project, the membership. Another order can end in a deadlock.
pub async fn confirm(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
    project_id: &str,
) -> Result<ProjectGrant, HttpError> {
    let account = transaction
        .query_opt(
            r#"SELECT role = 'admin' FROM public."user" WHERE id = $1 FOR SHARE"#,
            &[&user.id],
        )
        .await?
        .ok_or_else(forbidden)?;
    let project = transaction
        .query_opt(
            r#"SELECT "isArchived" FROM public.project WHERE id = $1 FOR UPDATE"#,
            &[&project_id],
        )
        .await?
        .ok_or_else(not_found)?;
    let member = transaction
        .query_opt(
            r#"
        SELECT "projectRole"::text FROM public.project_membership
        WHERE "projectId" = $1 AND "userId" = $2 FOR SHARE
    "#,
            &[&project_id, &user.id],
        )
        .await?;
    Ok(ProjectGrant::new(
        project_id,
        project.get(0),
        account.get(0),
        member.as_ref().map(|row| row.get(0)),
    ))
}

/// [`confirm`] for a write that needs `role` in an active project.
pub async fn confirm_active(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
    project_id: &str,
    role: ProjectRole,
) -> Result<ProjectGrant, HttpError> {
    let grant = confirm(transaction, user, project_id).await?;
    grant.require_active()?;
    grant.require(role)?;
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_higher_role_includes_the_lower_ones() {
        let allowed = |granted, required| {
            ProjectGrant {
                project_id: "p".into(),
                archived: false,
                admin: false,
                role: granted,
            }
            .require(required)
            .is_ok()
        };
        use ProjectRole::{Maintainer, Owner, Viewer};
        assert!(allowed(Some(Owner), Viewer) && allowed(Some(Owner), Owner));
        assert!(allowed(Some(Maintainer), Viewer) && !allowed(Some(Maintainer), Owner));
        assert!(!allowed(Some(Viewer), Maintainer) && !allowed(None, Viewer));
    }
}
