use super::{
    CurrentUser,
    project::{self, ProjectRole},
    session::API_KEY_PREFIX,
};
use crate::server::{error::HttpError, http::cookies::read_token, state::ServerState};
use axum::{
    extract::{FromRequestParts, RawPathParams},
    http::request::Parts,
};
use std::marker::PhantomData;

/// A request with a session, not with an API key. Every route whose effect goes on
/// after the key is deleted asks for it: a new account, password, role, key or
/// secret, a setting, an address that the server sends to, another place for the
/// files. So does a read that shows a secret. Otherwise whoever got hold of a key
/// would keep the access after its deletion.
///
/// Name it after the extractor of the role, so that a user without the role gets
/// that answer. A handler whose answer depends on it takes the `Result`.
pub struct SessionOnly;

impl FromRequestParts<ServerState> for SessionOnly {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, _: &ServerState) -> Result<Self, HttpError> {
        let token = read_token(&parts.headers).unwrap_or_default();
        if token.starts_with(API_KEY_PREFIX) {
            return Err(needs_session());
        }
        Ok(Self)
    }
}

fn needs_session() -> HttpError {
    HttpError::forbidden(
        "API_KEY_NEEDS_SESSION",
        "Sign in with your password to do this, an API key cannot",
    )
}

/// A platform administrator, also with an API key. See [`SessionOnly`].
pub struct AdminUser(pub CurrentUser);

impl FromRequestParts<ServerState> for AdminUser {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &ServerState) -> Result<Self, HttpError> {
        let user = CurrentUser::from_request_parts(parts, state).await?;
        if user.is_admin() {
            Ok(Self(user))
        } else {
            Err(admin_required())
        }
    }
}

pub fn admin_required() -> HttpError {
    HttpError::forbidden("ADMIN_REQUIRED", "Administrator access required")
}

/// The role that a [`ProjectAccess`] extractor demands.
pub trait RequiredRole {
    const ROLE: ProjectRole;
}

pub struct Viewer;
pub struct Maintainer;

impl RequiredRole for Viewer {
    const ROLE: ProjectRole = ProjectRole::Viewer;
}

impl RequiredRole for Maintainer {
    const ROLE: ProjectRole = ProjectRole::Maintainer;
}

/// Access to the active project `{projectId}`, checked before the handler runs.
pub struct ProjectAccess<R> {
    pub project_id: String,
    pub user: CurrentUser,
    /// The user may also change the project. For reads that hide something
    /// from viewers.
    pub maintains: bool,
    required: PhantomData<R>,
}

/// Any member of the project.
pub type ProjectViewer = ProjectAccess<Viewer>;
/// A maintainer or an owner of the project.
pub type ProjectMaintainer = ProjectAccess<Maintainer>;

impl<R: RequiredRole> FromRequestParts<ServerState> for ProjectAccess<R> {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &ServerState) -> Result<Self, HttpError> {
        let user = CurrentUser::from_request_parts(parts, state).await?;
        let params = RawPathParams::from_request_parts(parts, state)
            .await
            .map_err(HttpError::internal)?;
        let project_id = params
            .iter()
            .find(|(name, _)| *name == "projectId")
            .map(|(_, value)| value)
            .ok_or_else(|| HttpError::internal("the route has no {projectId} parameter"))?;
        let grant = project::grant(state, &user, project_id).await?;
        grant.require_active()?;
        grant.require(R::ROLE)?;
        Ok(Self {
            maintains: grant.allows(ProjectRole::Maintainer),
            project_id: grant.project_id,
            user,
            required: PhantomData,
        })
    }
}
