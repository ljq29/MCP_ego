//! Content-addressed-on-read artifacts: uploaded inputs and files produced by a
//! run. Callers address artifacts by an opaque ID; no caller-supplied path ever
//! reaches the filesystem.
//!
//! Layout under `<home>/artifacts`:
//! `art_<random>/data` and `art_<random>/meta.json`.
//!
//! The store enforces a per-file limit, a total capacity and a TTL. Artifacts
//! pinned by a queued or running run are never evicted or deleted.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::hex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactMeta {
    pub id: String,
    /// A display name only. Never used as a filesystem path.
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
    pub created_at: String,
    /// `upload` or `run`.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Persistence wrapper: the public representation plus an internal creation
/// timestamp used for TTL and eviction order.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMeta {
    #[serde(flatten)]
    meta: ArtifactMeta,
    #[serde(default)]
    created_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactPage {
    pub items: Vec<ArtifactMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("invalid artifact id")]
    InvalidId,
    #[error("artifact {0} was not found")]
    NotFound(String),
    #[error("artifact is still used by an active run")]
    InUse,
    #[error("artifact is {size} bytes; the limit is {limit} bytes")]
    TooLarge { size: u64, limit: u64 },
    #[error("artifact storage is full; delete artifacts or raise the limit")]
    Capacity,
    #[error("{operation} {path}: {source}")]
    Io {
        operation: &'static str,
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("serialize artifact metadata: {0}")]
    Meta(#[from] serde_json::Error),
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> ArtifactError {
    ArtifactError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn rfc3339_from_ms(millis: u64) -> String {
    let time = UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .unwrap_or(UNIX_EPOCH);
    humantime::format_rfc3339_millis(time).to_string()
}

fn new_id() -> String {
    format!("art_{}", hex::hex(&rand::random::<[u8; 16]>()))
}

fn valid_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("art_") else {
        return false;
    };
    (8..=48).contains(&rest.len())
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn sanitize_name(raw: Option<&str>) -> String {
    let raw = raw.unwrap_or("").trim();
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '"' | '\\' | '\r' | '\n'))
        .take(200)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "artifact".to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn sanitize_content_type(raw: Option<&str>) -> String {
    let value = raw.unwrap_or("").trim();
    let value: String = value
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '"' && *ch != '\\')
        .take(127)
        .collect();
    if value.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        value
    }
}

/// Run outputs keep their relative path as a display name (`out/result.txt`),
/// but traversal components are dropped. The name is never used as a path.
fn sanitize_output_name(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .take(16)
        .collect();
    let joined = parts.join("/");
    let cleaned: String = joined
        .chars()
        .filter(|ch| !ch.is_control())
        .take(255)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "artifact".to_owned()
    } else {
        cleaned.to_owned()
    }
}

#[derive(Debug)]
struct Entry {
    meta: ArtifactMeta,
    created_unix_ms: u64,
    pins: usize,
    seq: u64,
}

#[derive(Debug, Default)]
struct Index {
    entries: HashMap<String, Entry>,
    total: u64,
    reserved: u64,
    next_seq: u64,
}

struct Inner {
    root: PathBuf,
    max_bytes: u64,
    max_file_bytes: u64,
    ttl: Duration,
    index: Mutex<Index>,
    upload_slots: Arc<Semaphore>,
    download_slots: Arc<Semaphore>,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Evict expired and then oldest unpinned artifacts until `size` more bytes
    /// fit. Removals are synchronous because the index lock is held; artifact
    /// directories are small metadata plus one file.
    fn make_room(&self, index: &mut Index, size: u64) -> Result<(), ArtifactError> {
        if self.ttl > Duration::ZERO {
            let ttl_ms = u64::try_from(self.ttl.as_millis()).unwrap_or(u64::MAX);
            let now = now_ms();
            let expired: Vec<String> = index
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.pins == 0 && now.saturating_sub(entry.created_unix_ms) > ttl_ms
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                if let Some(entry) = index.entries.remove(&id) {
                    index.total = index.total.saturating_sub(entry.meta.size);
                    let _ = fs::remove_dir_all(self.root.join(&id));
                }
            }
        }
        while index
            .total
            .saturating_add(index.reserved)
            .saturating_add(size)
            > self.max_bytes
        {
            let victim = index
                .entries
                .iter()
                .filter(|(_, entry)| entry.pins == 0)
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(id, _)| id.clone());
            let Some(id) = victim else {
                return Err(ArtifactError::Capacity);
            };
            if let Some(entry) = index.entries.remove(&id) {
                index.total = index.total.saturating_sub(entry.meta.size);
                let _ = fs::remove_dir_all(self.root.join(&id));
            }
        }
        Ok(())
    }

    fn commit(&self, meta: ArtifactMeta, created_unix_ms: u64) {
        let size = meta.size;
        let mut index = self.lock();
        index.reserved = index.reserved.saturating_sub(size);
        index.total = index.total.saturating_add(size);
        index.next_seq = index.next_seq.saturating_add(1);
        let seq = index.next_seq;
        index.entries.insert(
            meta.id.clone(),
            Entry {
                meta,
                created_unix_ms,
                pins: 0,
                seq,
            },
        );
    }

    fn release(&self, size: u64) {
        let mut index = self.lock();
        index.reserved = index.reserved.saturating_sub(size);
    }
}

#[derive(Clone)]
pub struct ArtifactStore {
    inner: Arc<Inner>,
}

impl ArtifactStore {
    /// Open (or create) the store and prune expired and excess artifacts from
    /// previous runs. No artifact is pinned at startup.
    pub fn new(
        root: PathBuf,
        max_bytes: u64,
        max_file_bytes: u64,
        ttl: Duration,
    ) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        crate::config::restrict_dir(&root)?;
        let mut metas: Vec<StoredMeta> = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                // A leftover temporary directory from an interrupted upload.
                let _ = fs::remove_dir_all(entry.path());
                continue;
            }
            if !valid_id(name) {
                continue;
            }
            let dir = entry.path();
            let meta_path = dir.join("meta.json");
            let data_path = dir.join("data");
            let mut stored = match fs::read(&meta_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<StoredMeta>(&bytes).ok())
            {
                Some(stored) if stored.meta.id.as_str() == name && data_path.is_file() => stored,
                _ => {
                    let _ = fs::remove_dir_all(&dir);
                    continue;
                }
            };
            stored.meta.size = fs::metadata(&data_path)?.len();
            if stored.meta.size > max_file_bytes.max(1) {
                let _ = fs::remove_dir_all(&dir);
                continue;
            }
            if stored.created_unix_ms == 0 {
                stored.created_unix_ms = now_ms();
            }
            metas.push(stored);
        }
        metas.sort_by_key(|stored| (stored.created_unix_ms, stored.meta.id.clone()));
        let mut index = Index::default();
        for stored in metas {
            index.total = index.total.saturating_add(stored.meta.size);
            index.next_seq = index.next_seq.saturating_add(1);
            let seq = index.next_seq;
            index.entries.insert(
                stored.meta.id.clone(),
                Entry {
                    meta: stored.meta,
                    created_unix_ms: stored.created_unix_ms,
                    pins: 0,
                    seq,
                },
            );
        }
        let inner = Arc::new(Inner {
            root,
            max_bytes: max_bytes.max(1),
            max_file_bytes: max_file_bytes.max(1),
            ttl,
            index: Mutex::new(index),
            upload_slots: Arc::new(Semaphore::new(8)),
            download_slots: Arc::new(Semaphore::new(8)),
        });
        {
            let mut index = inner.lock();
            let _ = inner.make_room(&mut index, 0);
        }
        Ok(Self { inner })
    }

    pub fn max_file_bytes(&self) -> u64 {
        self.inner.max_file_bytes
    }

    pub fn total_bytes(&self) -> u64 {
        let index = self.inner.lock();
        index.total
    }

    pub fn count(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn get(&self, id: &str) -> Option<ArtifactMeta> {
        self.prune_expired();
        if !valid_id(id) {
            return None;
        }
        self.inner
            .lock()
            .entries
            .get(id)
            .map(|entry| entry.meta.clone())
    }

    /// Remove expired, unpinned artifacts immediately. Called on lookups/list,
    /// before capacity eviction, and periodically by the server.
    pub fn prune_expired(&self) {
        if self.inner.ttl.is_zero() {
            return;
        }
        let ttl_ms = u64::try_from(self.inner.ttl.as_millis()).unwrap_or(u64::MAX);
        let now = now_ms();
        let mut index = self.inner.lock();
        let expired: Vec<String> = index
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.pins == 0 && now.saturating_sub(entry.created_unix_ms) > ttl_ms
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(entry) = index.entries.remove(&id) {
                index.total = index.total.saturating_sub(entry.meta.size);
                let _ = fs::remove_dir_all(self.inner.root.join(&id));
            }
        }
    }

    /// Bound concurrent artifact downloads. The permit is held by the response
    /// stream until the client finishes or disconnects.
    pub async fn download_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ArtifactError> {
        self.inner
            .download_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ArtifactError::Capacity)
    }

    pub async fn open(&self, id: &str) -> Result<(ArtifactMeta, tokio::fs::File), ArtifactError> {
        let meta = self
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.to_owned()))?;
        let path = self.inner.root.join(id).join("data");
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|source| io_error("open", &path, source))?;
        Ok((meta, file))
    }

    pub async fn read_bytes(&self, id: &str) -> Result<Vec<u8>, ArtifactError> {
        let meta = self
            .get(id)
            .ok_or_else(|| ArtifactError::NotFound(id.to_owned()))?;
        let path = self.inner.root.join(id).join("data");
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|source| io_error("read", &path, source))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != meta.size {
            return Err(ArtifactError::NotFound(id.to_owned()));
        }
        Ok(bytes)
    }

    pub fn list(&self, limit: usize, cursor: Option<u64>) -> ArtifactPage {
        self.prune_expired();
        let index = self.inner.lock();
        let mut entries: Vec<&Entry> = index
            .entries
            .values()
            .filter(|entry| cursor.is_none_or(|cursor| entry.seq < cursor))
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.seq));
        let limit = limit.clamp(1, 100);
        let more = entries.len() > limit;
        let items: Vec<ArtifactMeta> = entries
            .iter()
            .take(limit)
            .map(|entry| entry.meta.clone())
            .collect();
        let next_cursor = more
            .then(|| entries[limit - 1].seq.to_string())
            .filter(|_| !items.is_empty());
        ArtifactPage { items, next_cursor }
    }

    /// Pin every id in `ids` (duplicates increment once per occurrence). All
    /// ids must exist; nothing is pinned when one is missing.
    pub fn pin(&self, ids: &[String]) -> Result<(), ArtifactError> {
        let mut index = self.inner.lock();
        for id in ids {
            if !index.entries.contains_key(id) {
                return Err(ArtifactError::NotFound(id.clone()));
            }
        }
        for id in ids {
            if let Some(entry) = index.entries.get_mut(id) {
                entry.pins = entry.pins.saturating_add(1);
            }
        }
        Ok(())
    }

    pub fn unpin(&self, ids: &[String]) {
        let mut index = self.inner.lock();
        for id in ids {
            if let Some(entry) = index.entries.get_mut(id) {
                entry.pins = entry.pins.saturating_sub(1);
            }
        }
    }

    pub async fn delete(&self, id: &str) -> Result<(), ArtifactError> {
        if !valid_id(id) {
            return Err(ArtifactError::InvalidId);
        }
        let dir = {
            let mut index = self.inner.lock();
            let Some(entry) = index.entries.get(id) else {
                return Err(ArtifactError::NotFound(id.to_owned()));
            };
            if entry.pins > 0 {
                return Err(ArtifactError::InUse);
            }
            let size = entry.meta.size;
            index.entries.remove(id);
            index.total = index.total.saturating_sub(size);
            self.inner.root.join(id)
        };
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(io_error("delete", &dir, source)),
        }
    }

    /// Store bytes produced by a run. The caller is responsible for the output
    /// limits; this enforces the per-artifact and store capacities.
    pub async fn put_bytes(
        &self,
        name: &str,
        content_type: &str,
        bytes: &[u8],
        run_id: Option<&str>,
    ) -> Result<ArtifactMeta, ArtifactError> {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > self.inner.max_file_bytes {
            return Err(ArtifactError::TooLarge {
                size,
                limit: self.inner.max_file_bytes,
            });
        }
        let id = new_id();
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let created_unix_ms = now_ms();
        let meta = ArtifactMeta {
            id: id.clone(),
            name: if run_id.is_some() {
                sanitize_output_name(name)
            } else {
                sanitize_name(Some(name))
            },
            size,
            sha256: hex::hex(&hasher.finalize()),
            content_type: sanitize_content_type(Some(content_type)),
            created_at: rfc3339_from_ms(created_unix_ms),
            source: if run_id.is_some() { "run" } else { "upload" }.to_owned(),
            run_id: run_id.map(str::to_owned),
        };

        {
            let mut index = self.inner.lock();
            self.inner.make_room(&mut index, size)?;
            index.reserved = index.reserved.saturating_add(size);
        }

        let result = self.write_artifact(&meta, created_unix_ms, bytes).await;
        match result {
            Ok(()) => {
                self.inner.commit(meta.clone(), created_unix_ms);
                Ok(meta)
            }
            Err(err) => {
                self.inner.release(size);
                Err(err)
            }
        }
    }

    async fn write_artifact(
        &self,
        meta: &ArtifactMeta,
        created_unix_ms: u64,
        bytes: &[u8],
    ) -> Result<(), ArtifactError> {
        let temp = self.inner.root.join(format!(".tmp-{}", meta.id));
        let final_dir = self.inner.root.join(&meta.id);
        let result = async {
            tokio::fs::create_dir_all(&temp)
                .await
                .map_err(|source| io_error("create", &temp, source))?;
            tokio::fs::write(temp.join("data"), bytes)
                .await
                .map_err(|source| io_error("write", &temp.join("data"), source))?;
            let stored = StoredMeta {
                meta: meta.clone(),
                created_unix_ms,
            };
            let json = serde_json::to_vec(&stored)?;
            tokio::fs::write(temp.join("meta.json"), json)
                .await
                .map_err(|source| io_error("write", &temp.join("meta.json"), source))?;
            tokio::fs::rename(&temp, &final_dir)
                .await
                .map_err(|source| io_error("rename", &temp, source))
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(&temp).await;
        }
        result
    }

    /// Start a streaming upload. Call [`Upload::finish`] on success or
    /// [`Upload::abort`] on failure.
    pub async fn begin_upload(
        &self,
        name: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<Upload, ArtifactError> {
        let permit = self
            .inner
            .upload_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ArtifactError::Capacity)?;
        let id = new_id();
        let temp = self.inner.root.join(format!(".tmp-{id}"));
        tokio::fs::create_dir_all(&temp)
            .await
            .map_err(|source| io_error("create", &temp, source))?;
        let data = temp.join("data");
        let file = tokio::fs::File::create(&data)
            .await
            .map_err(|source| io_error("create", &data, source))?;
        Ok(Upload {
            store: self.clone(),
            id,
            name: sanitize_name(name),
            content_type: sanitize_content_type(content_type),
            temp: Some(temp),
            file: Some(file),
            hasher: Sha256::new(),
            size: 0,
            _permit: permit,
        })
    }
}

/// One streaming upload in progress.
pub struct Upload {
    store: ArtifactStore,
    id: String,
    name: String,
    content_type: String,
    temp: Option<PathBuf>,
    file: Option<tokio::fs::File>,
    hasher: Sha256,
    size: u64,
    _permit: OwnedSemaphorePermit,
}

impl Upload {
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), ArtifactError> {
        let size = self
            .size
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if size > self.store.inner.max_file_bytes {
            return Err(ArtifactError::TooLarge {
                size,
                limit: self.store.inner.max_file_bytes,
            });
        }
        let Some(file) = self.file.as_mut() else {
            return Err(ArtifactError::InvalidId);
        };
        file.write_all(bytes)
            .await
            .map_err(|source| ArtifactError::Io {
                operation: "write",
                path: self.id.clone(),
                source,
            })?;
        self.hasher.update(bytes);
        self.size = size;
        Ok(())
    }

    pub async fn finish(mut self) -> Result<ArtifactMeta, ArtifactError> {
        let Some(mut file) = self.file.take() else {
            return Err(ArtifactError::InvalidId);
        };
        file.flush().await.map_err(|source| ArtifactError::Io {
            operation: "flush",
            path: self.id.clone(),
            source,
        })?;
        file.sync_all().await.map_err(|source| ArtifactError::Io {
            operation: "sync",
            path: self.id.clone(),
            source,
        })?;
        drop(file);

        let size = self.size;
        let created_unix_ms = now_ms();
        let meta = ArtifactMeta {
            id: self.id.clone(),
            name: self.name.clone(),
            size,
            sha256: hex::hex(&self.hasher.finalize_reset()),
            content_type: self.content_type.clone(),
            created_at: rfc3339_from_ms(created_unix_ms),
            source: "upload".to_owned(),
            run_id: None,
        };
        {
            let mut index = self.store.inner.lock();
            self.store.inner.make_room(&mut index, size)?;
            index.reserved = index.reserved.saturating_add(size);
        }

        let Some(temp) = self.temp.take() else {
            self.store.inner.release(size);
            return Err(ArtifactError::InvalidId);
        };
        let final_dir = self.store.inner.root.join(&meta.id);
        let result = async {
            let stored = StoredMeta {
                meta: meta.clone(),
                created_unix_ms,
            };
            let json = serde_json::to_vec(&stored)?;
            tokio::fs::write(temp.join("meta.json"), json)
                .await
                .map_err(|source| io_error("write", &temp.join("meta.json"), source))?;
            tokio::fs::rename(&temp, &final_dir)
                .await
                .map_err(|source| io_error("rename", &temp, source))
        }
        .await;
        match result {
            Ok(()) => {
                self.store.inner.commit(meta.clone(), created_unix_ms);
                Ok(meta)
            }
            Err(err) => {
                self.store.inner.release(size);
                let _ = tokio::fs::remove_dir_all(&temp).await;
                Err(err)
            }
        }
    }

    pub async fn abort(mut self) {
        self.file.take();
        if let Some(temp) = self.temp.take() {
            let _ = tokio::fs::remove_dir_all(temp).await;
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // Best effort for a cancelled request; startup also removes `.tmp-*`.
        if let Some(temp) = self.temp.take() {
            let _ = fs::remove_dir_all(temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(temp: &tempfile::TempDir) -> Result<ArtifactStore, Box<dyn std::error::Error>> {
        Ok(ArtifactStore::new(
            temp.path().join("artifacts"),
            1024,
            256,
            Duration::from_secs(3600),
        )?)
    }

    #[tokio::test]
    async fn stores_lists_and_deletes_artifacts() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = store(&temp)?;
        let meta = store
            .put_bytes("out/a.txt", "text/plain", b"hello", Some("run-1"))
            .await?;
        assert_eq!(meta.name, "out/a.txt");
        assert_eq!(meta.size, 5);
        assert_eq!(store.read_bytes(&meta.id).await?, b"hello");
        let page = store.list(10, None);
        assert_eq!(page.items.len(), 1);
        assert!(page.next_cursor.is_none());

        store.delete(&meta.id).await?;
        assert!(store.get(&meta.id).is_none());
        assert!(matches!(
            store.delete(&meta.id).await,
            Err(ArtifactError::NotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn pins_prevent_deletion_and_eviction() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = store(&temp)?;
        let pinned = store
            .put_bytes("in.txt", "text/plain", &[0_u8; 100], None)
            .await?;
        store.pin(std::slice::from_ref(&pinned.id))?;
        assert!(matches!(
            store.delete(&pinned.id).await,
            Err(ArtifactError::InUse)
        ));

        // The store is 1024 bytes; fill it while the pinned artifact exists.
        for index in 0..3_u8 {
            store
                .put_bytes("x.bin", "application/octet-stream", &[index; 200], None)
                .await?;
        }
        assert!(store.get(&pinned.id).is_some());
        store.unpin(std::slice::from_ref(&pinned.id));
        store.delete(&pinned.id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn enforces_the_per_file_limit() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = store(&temp)?;
        let result = store
            .put_bytes("big.bin", "application/octet-stream", &[0_u8; 300], None)
            .await;
        assert!(matches!(result, Err(ArtifactError::TooLarge { .. })));
        Ok(())
    }

    #[tokio::test]
    async fn streaming_upload_round_trips() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = store(&temp)?;
        let mut upload = store
            .begin_upload(Some("dir/input.txt"), Some("text/plain"))
            .await?;
        upload.write(b"he").await?;
        upload.write(b"llo").await?;
        let meta = upload.finish().await?;
        assert_eq!(meta.size, 5);
        assert_eq!(store.read_bytes(&meta.id).await?, b"hello");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_traversal_ids_without_touching_disk() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let store = store(&temp)?;
        assert!(store.get("../etc/passwd").is_none());
        assert!(matches!(
            store.delete("..").await,
            Err(ArtifactError::InvalidId)
        ));
        Ok(())
    }

    #[test]
    fn rejects_invalid_ids_and_sanitizes_names() {
        assert!(valid_id("art_0123456789abcdef"));
        assert!(!valid_id("art_../x"));
        assert!(!valid_id("other_0123456789"));
        assert_eq!(sanitize_name(Some("../../etc/passwd")), "passwd");
        assert_eq!(sanitize_name(Some("a\r\nb")), "ab");
        assert_eq!(sanitize_name(None), "artifact");
    }
    #[tokio::test]
    async fn expired_artifacts_are_hidden_and_removed() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = ArtifactStore::new(
            temp.path().join("artifacts"),
            4096,
            4096,
            Duration::from_millis(20),
        )?;
        let meta = store
            .put_bytes("expire.txt", "text/plain", b"x", None)
            .await?;
        assert!(store.get(&meta.id).is_some());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(store.get(&meta.id).is_none());
        assert!(store.list(10, None).items.is_empty());
        assert!(!temp.path().join("artifacts").join(&meta.id).exists());
        Ok(())
    }

    #[test]
    fn artifact_page_omits_a_missing_cursor() -> Result<(), serde_json::Error> {
        let page = ArtifactPage {
            items: Vec::new(),
            next_cursor: None,
        };
        let value = serde_json::to_value(page)?;
        assert!(value.get("next_cursor").is_none());
        Ok(())
    }
}
