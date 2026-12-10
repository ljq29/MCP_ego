//! Bearer authentication shared by the REST API, the MCP endpoint and the
//! setup page.

use std::path::PathBuf;

use axum::http::{HeaderMap, Uri, header};

use crate::tokens::{Principal, TokenError, TokenStore};

#[derive(Debug, Clone)]
pub struct AuthState {
    pub tokens: TokenStore,
    pub allow_query_token: bool,
    pub home: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error("token lookup task failed: {0}")]
    Join(String),
}

pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// One unambiguous `token` query parameter. Duplicate or empty values fail
/// closed rather than guessing which one the caller meant.
pub fn query_token(uri: &Uri) -> Option<String> {
    let values: Vec<String> = url::form_urlencoded::parse(uri.query()?.as_bytes())
        .filter(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .collect();
    let [token] = values.as_slice() else {
        return None;
    };
    (!token.is_empty()).then(|| token.clone())
}

/// An Authorization header, even an invalid one, suppresses query fallback so
/// a bad header cannot silently become a valid URL credential.
pub fn presented_token(headers: &HeaderMap, uri: &Uri, allow_query_token: bool) -> Option<String> {
    if headers.contains_key(header::AUTHORIZATION) {
        return bearer_token(headers);
    }
    if allow_query_token {
        return query_token(uri);
    }
    None
}

pub async fn principal_for_token(
    auth: &AuthState,
    token: &str,
) -> Result<Option<Principal>, AuthError> {
    let tokens = auth.tokens.clone();
    let token = token.to_owned();
    tokio::task::spawn_blocking(move || tokens.authenticate(&token))
        .await
        .map_err(|err| AuthError::Join(err.to_string()))?
        .map_err(AuthError::Token)
}

/// Authenticate an optional credential. Returns the principal and the raw
/// token (for the setup page's snippets), or `None` when absent or invalid.
pub async fn optional_principal(
    auth: &AuthState,
    headers: &HeaderMap,
    uri: &Uri,
) -> Option<(Principal, String)> {
    let token = presented_token(headers, uri, auth.allow_query_token)?;
    match principal_for_token(auth, &token).await {
        Ok(Some(principal)) => Some((principal, token)),
        Ok(None) => None,
        Err(err) => {
            tracing::error!(%err, "authenticate token");
            None
        }
    }
}
