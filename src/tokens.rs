//! Per-client bearer tokens and their scopes. Only SHA-256 digests are stored,
//! so the token file cannot be replayed if it leaks. The file is re-read on
//! every request, which makes `token revoke` take effect without a restart.
//!
//! Tokens written by older versions have no `scope` field; they load as
//! `execute`, which preserves their previous (full run) behaviour.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::write_private;

const TOKEN_PREFIX: &str = "egb_";

/// What a token may do. Ordered from least to most privileged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Read status, output and artifacts; no execution or mutation.
    ReadOnly,
    /// Read, create runs, upload and delete artifacts.
    #[default]
    Execute,
    /// Everything, including persisted settings changes.
    Admin,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::Execute => "execute",
            Self::Admin => "admin",
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "readonly" | "read-only" | "read_only" => Ok(Self::ReadOnly),
            "execute" => Ok(Self::Execute),
            "admin" => Ok(Self::Admin),
            other => Err(format!(
                "unknown scope {other:?}; use readonly, execute or admin"
            )),
        }
    }
}

/// The authenticated caller, placed in request extensions by the auth layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Principal {
    pub name: String,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientEntry {
    pub name: String,
    pub token_sha256: String,
    pub created_at: String,
    /// Missing in files written before scopes existed; defaults to `execute`.
    #[serde(default)]
    pub scope: Scope,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    clients: Vec<ClientEntry>,
}

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("client name must be 1-64 ASCII letters, digits, '-', '_' or '.': {0:?}")]
    InvalidName(String),
    #[error("a client named {0:?} already exists; revoke it first")]
    Exists(String),
    #[error("token must not be empty")]
    EmptyToken,
    #[error("read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
}

#[derive(Debug, Clone)]
pub struct TokenStore {
    path: PathBuf,
}

pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A fresh bearer token: `egb_` followed by 32 random bytes in URL-safe
/// base64 without padding.
pub fn generate_token() -> String {
    format!(
        "{TOKEN_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
    )
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

impl TokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<TokenFile, TokenError> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| TokenError::Parse {
                path: self.path.clone(),
                source,
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(TokenFile::default()),
            Err(source) => Err(TokenError::Read {
                path: self.path.clone(),
                source,
            }),
        }
    }

    fn save(&self, file: &TokenFile) -> Result<(), TokenError> {
        let bytes = serde_json::to_vec_pretty(file).map_err(|source| TokenError::Parse {
            path: self.path.clone(),
            source,
        })?;
        write_private(&self.path, &bytes).map_err(|source| TokenError::Write {
            path: self.path.clone(),
            source,
        })
    }

    /// Create a client with `scope` and return its token. The token is not
    /// stored and cannot be shown again.
    pub fn add(&self, name: &str, scope: Scope) -> Result<String, TokenError> {
        if !valid_name(name) {
            return Err(TokenError::InvalidName(name.to_owned()));
        }
        let mut file = self.load()?;
        if file.clients.iter().any(|client| client.name == name) {
            return Err(TokenError::Exists(name.to_owned()));
        }
        let token = generate_token();
        file.clients.push(ClientEntry {
            name: name.to_owned(),
            token_sha256: hash_token(&token),
            created_at: humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string(),
            scope,
        });
        self.save(&file)?;
        Ok(token)
    }

    /// Create or replace the token named `name` with `token` and `scope`.
    /// Any existing entry with the same name or the same token digest is
    /// removed first, so reusing a token across restarts never duplicates it.
    pub fn set_token(&self, name: &str, token: &str, scope: Scope) -> Result<(), TokenError> {
        if !valid_name(name) {
            return Err(TokenError::InvalidName(name.to_owned()));
        }
        if token.trim().is_empty() {
            return Err(TokenError::EmptyToken);
        }
        let mut file = self.load()?;
        let digest = hash_token(token);
        file.clients
            .retain(|client| client.name != name && client.token_sha256 != digest);
        file.clients.push(ClientEntry {
            name: name.to_owned(),
            token_sha256: digest,
            created_at: humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string(),
            scope,
        });
        self.save(&file)
    }

    /// Remove a client. Returns whether it existed.
    pub fn revoke(&self, name: &str) -> Result<bool, TokenError> {
        let mut file = self.load()?;
        let before = file.clients.len();
        file.clients.retain(|client| client.name != name);
        let removed = file.clients.len() != before;
        if removed {
            self.save(&file)?;
        }
        Ok(removed)
    }

    pub fn list(&self) -> Result<Vec<ClientEntry>, TokenError> {
        Ok(self.load()?.clients)
    }

    /// The principal that owns `token`, if any.
    pub fn authenticate(&self, token: &str) -> Result<Option<Principal>, TokenError> {
        let digest = hash_token(token);
        Ok(self
            .load()?
            .clients
            .into_iter()
            .find(|client| client.token_sha256 == digest)
            .map(|client| Principal {
                name: client.name,
                scope: client.scope,
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_token_authenticates_until_revoked() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));

        let token = store.add("pod-a", Scope::Execute)?;
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(
            store.authenticate(&token)?,
            Some(Principal {
                name: "pod-a".to_owned(),
                scope: Scope::Execute
            })
        );
        assert_eq!(store.authenticate("egb_wrong")?, None);

        let saved = fs::read_to_string(store.path())?;
        assert!(
            !saved.contains(&token),
            "plaintext token must not be stored"
        );

        assert!(store.revoke("pod-a")?);
        assert_eq!(store.authenticate(&token)?, None);
        assert!(!store.revoke("pod-a")?);
        Ok(())
    }

    #[test]
    fn rejects_duplicate_and_invalid_names() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        store.add("pod-a", Scope::Execute)?;
        assert!(matches!(
            store.add("pod-a", Scope::Execute),
            Err(TokenError::Exists(_))
        ));
        assert!(matches!(
            store.add("bad name", Scope::Execute),
            Err(TokenError::InvalidName(_))
        ));
        assert!(matches!(
            store.add("", Scope::Execute),
            Err(TokenError::InvalidName(_))
        ));
        Ok(())
    }

    #[test]
    fn honours_scopes_and_migrates_legacy_entries() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        let ro = store.add("ro", Scope::ReadOnly)?;
        let admin = store.add("admin", Scope::Admin)?;
        assert_eq!(
            store.authenticate(&ro)?.map(|principal| principal.scope),
            Some(Scope::ReadOnly)
        );
        assert_eq!(
            store.authenticate(&admin)?.map(|principal| principal.scope),
            Some(Scope::Admin)
        );

        // A token file from the previous release has no `scope` field.
        let legacy = serde_json::json!({
            "clients": [{
                "name": "old",
                "token_sha256": hash_token("egb_old"),
                "created_at": "2024-01-01T00:00:00Z"
            }]
        });
        fs::write(store.path(), serde_json::to_vec(&legacy)?)?;
        assert_eq!(
            store
                .authenticate("egb_old")?
                .map(|principal| principal.scope),
            Some(Scope::Execute)
        );
        Ok(())
    }

    #[test]
    fn tokens_are_unique() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        assert_ne!(
            store.add("a", Scope::Execute)?,
            store.add("b", Scope::Execute)?
        );
        Ok(())
    }

    #[test]
    fn set_token_upserts_and_replaces_the_old_token() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));

        store.set_token("config-agent", "egb_first-token_123", Scope::Execute)?;
        assert_eq!(
            store.authenticate("egb_first-token_123")?,
            Some(Principal {
                name: "config-agent".to_owned(),
                scope: Scope::Execute,
            })
        );

        store.set_token("config-agent", "egb_second-token_456", Scope::ReadOnly)?;
        assert_eq!(store.authenticate("egb_first-token_123")?, None);
        assert_eq!(
            store.authenticate("egb_second-token_456")?,
            Some(Principal {
                name: "config-agent".to_owned(),
                scope: Scope::ReadOnly,
            })
        );
        assert_eq!(store.list()?.len(), 1);

        let saved = fs::read_to_string(store.path())?;
        assert!(!saved.contains("egb_second-token_456"));
        assert!(saved.contains(&hash_token("egb_second-token_456")));
        Ok(())
    }

    #[test]
    fn set_token_rejects_empty_tokens_and_invalid_names() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        assert!(matches!(
            store.set_token("config-agent", "   ", Scope::Execute),
            Err(TokenError::EmptyToken)
        ));
        assert!(matches!(
            store.set_token("bad name", "egb_ok", Scope::Execute),
            Err(TokenError::InvalidName(_))
        ));
        assert!(store.list()?.is_empty());
        Ok(())
    }

    #[test]
    fn set_token_deduplicates_an_existing_digest_under_another_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        let token = store.add("old-name", Scope::Execute)?;
        store.set_token("config-agent", &token, Scope::Admin)?;
        assert_eq!(
            store.authenticate(&token)?,
            Some(Principal {
                name: "config-agent".to_owned(),
                scope: Scope::Admin,
            })
        );
        assert_eq!(store.list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn scopes_parse_from_the_cli() {
        assert_eq!("admin".parse::<Scope>(), Ok(Scope::Admin));
        assert_eq!("readonly".parse::<Scope>(), Ok(Scope::ReadOnly));
        assert_eq!("read-only".parse::<Scope>(), Ok(Scope::ReadOnly));
        assert!("root".parse::<Scope>().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_owner_only() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let store = TokenStore::new(temp.path().join("tokens.json"));
        store.add("a", Scope::Execute)?;
        let mode = fs::metadata(store.path())?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }
}
