//! Team-scoped build context uploads for Daytona 0.x (`push-access` +
//! `contextHashes`) and Daytona 2.x (`POST/PUT /api/v2/contexts` +
//! `context_upload_id`).
//!
//! Uploaded tar/gzipped-tar archives are validated on ingestion:
//! - Archive size is capped at [`MAX_CONTEXT_BYTES`], unpacked bytes at
//!   [`MAX_UNPACKED_BYTES`], and member count at [`MAX_ENTRIES`].
//! - Escaping member paths (`..`, leading `/`, NUL bytes), escaping symlinks
//!   or hard links, and device/FIFO entries are rejected with 400.
//! - Caller-supplied SHA-256 digests (`x-amz-content-sha256`,
//!   `x-content-sha256`, or a pinned 2.x slot digest) are verified against the
//!   uploaded bytes (422 on mismatch).
//! - Contexts are strictly keyed by team scope, expire after [`CONTEXT_TTL`],
//!   and have their backing files swept on expiry or deletion.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::Digest;
use subtle::ConstantTimeEq;

use crate::daytona::{v2_time, ApiError};
use crate::model::now_ms;

/// Largest uploaded build context archive (64 MiB).
pub const MAX_CONTEXT_BYTES: usize = 64 << 20;
/// Largest unpacked total bytes for one context or merged context set (256 MiB).
pub const MAX_UNPACKED_BYTES: u64 = 256 << 20;
/// Most tar entries allowed in one context or merged context set.
pub const MAX_ENTRIES: usize = 100_000;
/// Total stored bytes across all live contexts in one store (512 MiB).
pub const MAX_TOTAL_BYTES: usize = 512 << 20;
/// Maximum number of live contexts held by one store.
pub const MAX_CONTEXTS: usize = 256;
/// Maximum number of live contexts held by a single team.
const MAX_CONTEXTS_PER_TEAM: usize = 64;
/// Maximum live push-access grants.
const MAX_GRANTS: usize = 1024;
/// Maximum live push-access grants per team.
const MAX_GRANTS_PER_TEAM: usize = 128;
/// How long a build context (uploaded or pending) lives before sweep.
pub const CONTEXT_TTL: Duration = Duration::from_secs(3600);
/// How long a 0.x push-access session token remains valid.
pub const PUSH_GRANT_TTL: Duration = Duration::from_secs(1800);
/// Bucket name returned in 0.x `push-access` responses.
pub const BUCKET: &str = "daytona-volume-builds";

#[derive(Clone)]
struct PushGrant {
    token_digest: [u8; 32],
    team: String,
    org: String,
    expires: Instant,
}

struct StoredContext {
    file: Option<PathBuf>,
    sha256: Option<String>,
    expected_sha256: Option<String>,
    size: usize,
    created_ms: u64,
    expires_ms: u64,
    expires: Instant,
    ready: bool,
}

struct Inner {
    dir: PathBuf,
    grants: Vec<PushGrant>,
    /// Keyed by `(team_scope, context_id)`.
    contexts: HashMap<(String, String), StoredContext>,
    total_bytes: usize,
}

impl Inner {
    fn sweep(&mut self, now: Instant) {
        self.grants.retain(|g| g.expires > now);
        let expired: Vec<(String, String)> = self
            .contexts
            .iter()
            .filter(|(_, ctx)| ctx.expires <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(removed) = self.contexts.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.size);
                if let Some(file) = removed.file {
                    let _ = std::fs::remove_file(file);
                }
            }
        }
    }

    fn ensure_room(
        &mut self,
        incoming: usize,
        replacing: Option<&(String, String)>,
    ) -> Result<(), ApiError> {
        let existing_bytes = replacing
            .and_then(|k| self.contexts.get(k))
            .map_or(0, |c| c.size);
        let existing_count = usize::from(replacing.is_some_and(|k| self.contexts.contains_key(k)));
        let projected_count = self.contexts.len().saturating_sub(existing_count) + 1;
        let projected_bytes = self.total_bytes.saturating_sub(existing_bytes) + incoming;
        if let Some((team, _)) = replacing {
            let team_count = self
                .contexts
                .keys()
                .filter(|(t, _)| t == team)
                .count()
                .saturating_sub(existing_count)
                + 1;
            if team_count > MAX_CONTEXTS_PER_TEAM {
                return Err(ApiError::new(
                    507,
                    "per-team build context storage limit reached; delete or wait for expiry",
                ));
            }
        }
        if projected_count > MAX_CONTEXTS || projected_bytes > MAX_TOTAL_BYTES {
            return Err(ApiError::new(
                507,
                "build context storage limit reached; retry after abandoned uploads expire",
            ));
        }
        Ok(())
    }
}

/// Team-scoped storage for Daytona 0.x and 2.x build contexts.
pub struct ContextStore {
    inner: Mutex<Inner>,
}

impl Default for ContextStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ContextStore {
    fn drop(&mut self) {
        let dir = self.inner.lock().dir.clone();
        let _ = std::fs::remove_dir_all(dir);
    }
}

impl ContextStore {
    /// Create a fresh store backed by a private temporary directory.
    #[must_use]
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ih2-daytona-ctx-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let _ = create_private_dir(&dir);
        Self {
            inner: Mutex::new(Inner {
                dir,
                grants: Vec::new(),
                contexts: HashMap::new(),
                total_bytes: 0,
            }),
        }
    }

    /// Canonical scope string for a team (empty for an unscoped operator/node).
    #[must_use]
    pub fn scope(team: Option<&crate::ownership::TeamId>) -> String {
        team.map_or_else(String::new, |t| format!("team:{}", t.as_str()))
    }

    /// Organization identifier exposed in 0.x `push-access` URLs.
    #[must_use]
    pub fn org_id(team: Option<&crate::ownership::TeamId>) -> String {
        team.map_or_else(|| "ironhypervisor".to_string(), |t| t.as_str().to_string())
    }

    /// Issue short-lived 0.x S3-compatible push credentials scoped to `(team, org)`.
    pub fn issue_push_access(&self, base_url: &str, team: &str, org: &str) -> Value {
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let token_digest: [u8; 32] = sha2::Sha256::digest(token.as_bytes()).into();
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        let team_grants = inner.grants.iter().filter(|g| g.team == team).count();
        if team_grants >= MAX_GRANTS_PER_TEAM {
            if let Some(pos) = inner.grants.iter().position(|g| g.team == team) {
                inner.grants.remove(pos);
            }
        }
        if inner.grants.len() >= MAX_GRANTS {
            inner.grants.remove(0);
        }
        inner.grants.push(PushGrant {
            token_digest,
            team: team.to_string(),
            org: org.to_string(),
            expires: now + PUSH_GRANT_TTL,
        });
        json!({
            "storageUrl": format!("{base_url}/api/object-storage/s3"),
            "accessKey": "ih-context",
            "secret": "ih-context",
            "sessionToken": token,
            "bucket": BUCKET,
            "organizationId": org,
        })
    }

    /// Validate a 0.x S3 `HEAD`/`PUT` request's bucket, session token, and org.
    ///
    /// # Errors
    ///
    /// 404 for an unknown bucket; 403 for a missing, expired, or mismatched token/org.
    pub fn authenticate_s3(
        &self,
        headers: &HeaderMap,
        query: Option<&str>,
        bucket: &str,
        org: &str,
    ) -> Result<String, ApiError> {
        if bucket != BUCKET {
            return Err(ApiError::new(404, format!("unknown bucket {bucket}")));
        }
        let token = headers
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .or_else(|| {
                query.and_then(|q| {
                    form_urlencoded::parse(q.as_bytes())
                        .find(|(k, _)| k.eq_ignore_ascii_case("x-amz-security-token"))
                        .map(|(_, v)| v.into_owned())
                })
            })
            .ok_or_else(|| ApiError::new(403, "missing object-storage session token"))?;
        let digest: [u8; 32] = sha2::Sha256::digest(token.as_bytes()).into();
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        let mut matched: Option<PushGrant> = None;
        for grant in &inner.grants {
            if bool::from(grant.token_digest.ct_eq(&digest)) && grant.expires > now {
                matched = Some(grant.clone());
            }
        }
        let Some(grant) = matched else {
            return Err(ApiError::new(
                403,
                "invalid or expired object-storage session token",
            ));
        };
        if grant.org != org {
            return Err(ApiError::new(
                403,
                "session token does not authorize this organization",
            ));
        }
        Ok(grant.team)
    }

    /// Whether `(team, hash)` is already stored and ready.
    #[must_use]
    pub fn has_ready(&self, team: &str, id: &str) -> bool {
        self.ready_meta(team, id).is_some()
    }

    /// `(sha256, size)` if `(team, id)` is stored and ready.
    #[must_use]
    pub fn ready_meta(&self, team: &str, id: &str) -> Option<(String, usize)> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        inner
            .contexts
            .get(&(team.to_string(), id.to_string()))
            .filter(|c| c.ready)
            .and_then(|c| c.sha256.clone().map(|sha| (sha, c.size)))
    }

    /// Store a 0.x S3 context tar uploaded for `(team, hash)`.
    ///
    /// # Errors
    ///
    /// 400 for invalid hash or unsafe tar; 413 over size limit; 422 on digest mismatch;
    /// 507 when store quota is exhausted.
    pub fn put_s3(
        &self,
        team: &str,
        hash: &str,
        raw: &[u8],
        headers: &HeaderMap,
    ) -> Result<String, ApiError> {
        validate_context_id(hash)?;
        let expected = expected_sha256_from_headers(headers)?;
        self.store_bytes(team, hash, raw, expected.as_deref(), false)
            .map(|(sha, _)| sha)
    }

    /// Create a pending 2.x context upload slot (with optional pinned SHA-256).
    ///
    /// # Errors
    ///
    /// 400 for an invalid `expected_sha256`; 507 when store quota is exhausted.
    pub fn create_v2_pending(
        &self,
        base_url: &str,
        team: &str,
        expected_sha256: Option<String>,
    ) -> Result<Value, ApiError> {
        if let Some(ref digest) = expected_sha256 {
            validate_sha256_hex(digest)?;
        }
        let id = format!("ctx_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
        let now = Instant::now();
        let created_ms = now_ms();
        let expires_ms = created_ms.saturating_add(CONTEXT_TTL.as_millis() as u64);
        let key = (team.to_string(), id.clone());
        let mut inner = self.inner.lock();
        inner.sweep(now);
        inner.ensure_room(0, Some(&key))?;
        inner.contexts.insert(
            key,
            StoredContext {
                file: None,
                sha256: None,
                expected_sha256,
                size: 0,
                created_ms,
                expires_ms,
                expires: now + CONTEXT_TTL,
                ready: false,
            },
        );
        Ok(json!({
            "id": id,
            "status": "pending",
            "upload_url": format!("{base_url}/api/v2/contexts/{id}"),
            "created_at": v2_time(created_ms),
            "expires_at": v2_time(expires_ms),
        }))
    }

    /// Create and immediately populate a 2.x context upload from raw tar/tar.gz bytes.
    ///
    /// # Errors
    ///
    /// As [`Self::put_s3`].
    pub fn create_v2_direct(
        &self,
        team: &str,
        raw: &[u8],
        headers: &HeaderMap,
    ) -> Result<Value, ApiError> {
        let id = format!("ctx_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
        let expected = expected_sha256_from_headers(headers)?;
        let (sha256, meta) = self.store_bytes(team, &id, raw, expected.as_deref(), false)?;
        Ok(json!({
            "id": id,
            "status": "ready",
            "sha256": sha256,
            "size": meta.0,
            "created_at": v2_time(meta.1),
            "expires_at": v2_time(meta.2),
        }))
    }

    /// Upload tar bytes into an existing team-owned 2.x context slot.
    ///
    /// # Errors
    ///
    /// 404 if missing, expired, or owned by another team; otherwise as [`Self::put_s3`].
    pub fn put_v2(
        &self,
        team: &str,
        id: &str,
        raw: &[u8],
        headers: &HeaderMap,
    ) -> Result<Value, ApiError> {
        validate_context_id(id)?;
        let header_sha = expected_sha256_from_headers(headers)?;
        let pinned = {
            let now = Instant::now();
            let mut inner = self.inner.lock();
            inner.sweep(now);
            let Some(existing) = inner.contexts.get(&(team.to_string(), id.to_string())) else {
                return Err(ApiError::new(404, format!("context {id} not found")));
            };
            existing.expected_sha256.clone()
        };
        if let (Some(a), Some(b)) = (&pinned, &header_sha) {
            if !a.eq_ignore_ascii_case(b) {
                return Err(ApiError::new(
                    422,
                    "context upload SHA-256 header conflicts with slot digest",
                ));
            }
        }
        let expected = pinned.or(header_sha);
        let (sha256, meta) = self.store_bytes(team, id, raw, expected.as_deref(), true)?;
        Ok(json!({
            "id": id,
            "status": "ready",
            "sha256": sha256,
            "size": meta.0,
            "created_at": v2_time(meta.1),
            "expires_at": v2_time(meta.2),
        }))
    }

    /// Inspect a team-owned 2.x context upload.
    ///
    /// # Errors
    ///
    /// 404 if missing, expired, or owned by another team.
    pub fn get_v2(&self, team: &str, id: &str) -> Result<Value, ApiError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        let Some(ctx) = inner.contexts.get(&(team.to_string(), id.to_string())) else {
            return Err(ApiError::new(404, format!("context {id} not found")));
        };
        Ok(json!({
            "id": id,
            "status": if ctx.ready { "ready" } else { "pending" },
            "sha256": ctx.sha256,
            "size": ctx.size,
            "created_at": v2_time(ctx.created_ms),
            "expires_at": v2_time(ctx.expires_ms),
        }))
    }

    /// Delete a team-owned 2.x context upload and remove its backing file.
    ///
    /// # Errors
    ///
    /// 404 if missing, expired, or owned by another team.
    pub fn delete_v2(&self, team: &str, id: &str) -> Result<(), ApiError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        let Some(removed) = inner.contexts.remove(&(team.to_string(), id.to_string())) else {
            return Err(ApiError::new(404, format!("context {id} not found")));
        };
        inner.total_bytes = inner.total_bytes.saturating_sub(removed.size);
        if let Some(file) = removed.file {
            let _ = std::fs::remove_file(file);
        }
        Ok(())
    }

    /// Verify every context ID exists, is ready, and belongs to `team`,
    /// returning their content SHA-256 digests in order.
    ///
    /// # Errors
    ///
    /// 404 if any context is missing, pending, expired, or owned by another team.
    pub fn resolve_digests(&self, team: &str, ids: &[String]) -> Result<Vec<String>, ApiError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.sweep(now);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(ctx) = inner
                .contexts
                .get(&(team.to_string(), id.clone()))
                .filter(|c| c.ready)
            else {
                return Err(ApiError::new(404, format!("build context {id} not found")));
            };
            let Some(sha) = &ctx.sha256 else {
                return Err(ApiError::new(404, format!("build context {id} not found")));
            };
            out.push(sha.clone());
        }
        Ok(out)
    }

    /// Merge all `ids` owned by `team` into a single normalized tar archive and
    /// return `(tar_bytes, sha256_hex)`.
    ///
    /// # Errors
    ///
    /// 404 if any context is missing, pending, expired, or owned by another team;
    /// 400/413/500 if reading or merging fails.
    pub fn merge_contexts(
        &self,
        team: &str,
        ids: &[String],
    ) -> Result<(Vec<u8>, String), ApiError> {
        let files: Vec<PathBuf> = {
            let now = Instant::now();
            let mut inner = self.inner.lock();
            inner.sweep(now);
            let mut paths = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(ctx) = inner
                    .contexts
                    .get(&(team.to_string(), id.clone()))
                    .filter(|c| c.ready)
                else {
                    return Err(ApiError::new(404, format!("build context {id} not found")));
                };
                let Some(file) = &ctx.file else {
                    return Err(ApiError::new(404, format!("build context {id} not found")));
                };
                paths.push(file.clone());
            }
            paths
        };

        if files.len() == 1 {
            let bytes = std::fs::read(&files[0])
                .map_err(|e| ApiError::new(500, format!("reading build context: {e}")))?;
            let digest = sha256_hex(&bytes);
            return Ok((bytes, digest));
        }

        let mut builder = tar::Builder::new(Vec::new());
        let mut total_unpacked = 0u64;
        let mut total_entries = 0usize;
        for path in files {
            let bytes = std::fs::read(&path)
                .map_err(|e| ApiError::new(500, format!("reading build context: {e}")))?;
            append_validated_tar(
                &bytes,
                &mut builder,
                &mut total_unpacked,
                &mut total_entries,
            )?;
        }
        let merged = builder
            .into_inner()
            .map_err(|e| ApiError::new(500, format!("building merged context tar: {e}")))?;
        let digest = sha256_hex(&merged);
        Ok((merged, digest))
    }

    /// Force expiration sweep (used by tests and periodic maintenance).
    #[cfg(test)]
    fn sweep_at(&self, now: Instant) {
        self.inner.lock().sweep(now);
    }

    fn store_bytes(
        &self,
        team: &str,
        id: &str,
        raw: &[u8],
        expected_sha256: Option<&str>,
        require_existing: bool,
    ) -> Result<(String, (usize, u64, u64)), ApiError> {
        if raw.len() > MAX_CONTEXT_BYTES {
            return Err(ApiError::new(
                413,
                format!("build context exceeds {} bytes", MAX_CONTEXT_BYTES),
            ));
        }
        if let Some(expected) = expected_sha256 {
            let actual = sha256_hex(raw);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(ApiError::new(
                    422,
                    format!("context upload SHA-256 is {actual}, expected {expected}"),
                ));
            }
        }
        let (normalized, norm_sha) = validate_and_normalize_tar(raw)?;
        let size = normalized.len();
        let now = Instant::now();
        let created_ms = now_ms();
        let expires_ms = created_ms.saturating_add(CONTEXT_TTL.as_millis() as u64);
        let key = (team.to_string(), id.to_string());

        let dir = {
            let mut inner = self.inner.lock();
            inner.sweep(now);
            if require_existing && !inner.contexts.contains_key(&key) {
                return Err(ApiError::new(404, format!("context {id} not found")));
            }
            inner.ensure_room(size, Some(&key))?;
            inner.dir.clone()
        };

        create_private_dir(&dir)
            .map_err(|e| ApiError::new(500, format!("preparing context directory: {e}")))?;
        let file = dir.join(format!("ctx-{}.tar", uuid::Uuid::new_v4().simple()));
        std::fs::write(&file, &normalized)
            .map_err(|e| ApiError::new(500, format!("storing build context: {e}")))?;

        let prev_file = {
            let mut inner = self.inner.lock();
            inner.sweep(now);
            if require_existing && !inner.contexts.contains_key(&key) {
                drop(inner);
                let _ = std::fs::remove_file(&file);
                return Err(ApiError::new(404, format!("context {id} not found")));
            }
            if let Err(err) = inner.ensure_room(size, Some(&key)) {
                drop(inner);
                let _ = std::fs::remove_file(&file);
                return Err(err);
            }
            let prev = inner.contexts.insert(
                key,
                StoredContext {
                    file: Some(file),
                    sha256: Some(norm_sha.clone()),
                    expected_sha256: expected_sha256.map(str::to_string),
                    size,
                    created_ms,
                    expires_ms,
                    expires: now + CONTEXT_TTL,
                    ready: true,
                },
            );
            let old = prev.as_ref().and_then(|p| p.file.clone());
            if let Some(prev) = prev {
                inner.total_bytes = inner.total_bytes.saturating_sub(prev.size);
            }
            inner.total_bytes += size;
            old
        };
        if let Some(old) = prev_file {
            let _ = std::fs::remove_file(old);
        }
        Ok((norm_sha, (size, created_ms, expires_ms)))
    }
}

/// Parse an S3 object key `{org}/{hash}/context.tar` into `(org, hash)`.
///
/// # Errors
///
/// 400 if the key does not have the expected three-segment form or contains an
/// invalid context hash.
pub fn parse_s3_key(key: &str) -> Result<(&str, &str), ApiError> {
    let trimmed = key.trim_start_matches('/');
    let mut parts = trimmed.split('/');
    let (Some(org), Some(hash), Some(file), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ApiError::new(
            400,
            format!("expected object key {{org}}/{{hash}}/context.tar, got {key:?}"),
        ));
    };
    if org.is_empty() || file != "context.tar" {
        return Err(ApiError::new(
            400,
            format!("expected object key {{org}}/{{hash}}/context.tar, got {key:?}"),
        ));
    }
    validate_context_id(hash)?;
    Ok((org, hash))
}

/// Extract optional `context_upload_id` / `context_upload_ids` from a 2.x
/// `POST /api/v2/images` JSON body.
///
/// # Errors
///
/// 400 if a field has the wrong type or contains an invalid context ID.
pub fn extract_v2_image_contexts(given: &Value) -> Result<Vec<String>, ApiError> {
    let mut out = Vec::new();
    match given.get("context_upload_id") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) => {
            validate_context_id(id)?;
            out.push(id.clone());
        }
        Some(_) => return Err(ApiError::new(400, "context_upload_id must be a string")),
    }
    match given.get("context_upload_ids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(ApiError::new(
                    400,
                    "at most 64 context_upload_ids are supported",
                ));
            }
            for item in items {
                let id = item
                    .as_str()
                    .ok_or_else(|| ApiError::new(400, "context_upload_ids must be strings"))?;
                validate_context_id(id)?;
                if !out.contains(&id.to_string()) {
                    out.push(id.to_string());
                }
            }
        }
        Some(_) => {
            return Err(ApiError::new(
                400,
                "context_upload_ids must be an array of strings",
            ))
        }
    }
    Ok(out)
}

/// Validate a 0.x context hash or 2.x context upload ID.
///
/// # Errors
///
/// 400 if empty, longer than 128 chars, or containing non-identifier characters.
pub fn validate_context_id(id: &str) -> Result<(), ApiError> {
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(ApiError::new(400, format!("invalid context id {id:?}")))
    }
}

fn validate_sha256_hex(hex: &str) -> Result<(), ApiError> {
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(ApiError::new(
            400,
            format!("expected 64-character hex SHA-256 digest, got {hex:?}"),
        ))
    }
}

fn expected_sha256_from_headers(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    if let Some(val) = headers
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = val.trim();
        validate_sha256_hex(trimmed)?;
        return Ok(Some(trimmed.to_string()));
    }
    if let Some(val) = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = val.trim();
        if trimmed.eq_ignore_ascii_case("UNSIGNED-PAYLOAD")
            || trimmed.starts_with("STREAMING-")
            || trimmed.is_empty()
        {
            return Ok(None);
        }
        validate_sha256_hex(trimmed)?;
        return Ok(Some(trimmed.to_string()));
    }
    Ok(None)
}

/// Validate a tar (or gzipped tar) archive, rejecting escaping paths, escaping
/// symlinks/hardlinks, special files, and archive bombs, and emit a clean
/// normalized uncompressed tar plus its SHA-256 hex digest.
///
/// # Errors
///
/// 400 for malformed or unsafe archive entries; 413 for size/entry limits.
pub fn validate_and_normalize_tar(raw: &[u8]) -> Result<(Vec<u8>, String), ApiError> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut total_unpacked = 0u64;
    let mut total_entries = 0usize;
    append_validated_tar(raw, &mut builder, &mut total_unpacked, &mut total_entries)?;
    let normalized = builder
        .into_inner()
        .map_err(|e| ApiError::new(500, format!("normalizing context archive: {e}")))?;
    if total_entries == 0 {
        return Err(ApiError::new(400, "build context archive is empty"));
    }
    let digest = sha256_hex(&normalized);
    Ok((normalized, digest))
}

/// Reader that aborts with `InvalidData` once more than `limit` decompressed
/// bytes have been read, preventing gzip/PAX header tar bombs from OOMing before
/// entry iteration begins.
struct CappedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? > 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed archive exceeds size limit",
                ));
            }
            return Ok(0);
        }
        let max_read = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max_read])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

fn has_symlink_ancestor(path: &str, symlinks: &HashSet<String>) -> bool {
    let mut cur = path;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if symlinks.contains(parent) {
            return true;
        }
        cur = parent;
    }
    false
}

fn append_validated_tar(
    raw: &[u8],
    out: &mut tar::Builder<Vec<u8>>,
    total_unpacked: &mut u64,
    total_entries: &mut usize,
) -> Result<(), ApiError> {
    let stream_limit = MAX_UNPACKED_BYTES
        .saturating_sub(*total_unpacked)
        .saturating_add(16 << 20);
    let is_gzip = raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b;
    let reader: Box<dyn Read + '_> = if is_gzip {
        Box::new(CappedReader {
            inner: flate2::read::GzDecoder::new(raw),
            remaining: stream_limit,
        })
    } else {
        Box::new(CappedReader {
            inner: raw,
            remaining: stream_limit,
        })
    };
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| ApiError::new(400, format!("invalid context tar archive: {e}")))?;
    let mut symlinks: HashSet<String> = HashSet::new();
    for entry in entries {
        let mut entry = entry.map_err(|e| {
            let code = if e.to_string().contains("exceeds size limit") {
                413
            } else {
                400
            };
            ApiError::new(code, format!("invalid context tar entry: {e}"))
        })?;
        *total_entries += 1;
        if *total_entries > MAX_ENTRIES {
            return Err(ApiError::new(
                413,
                format!("build context archive exceeds {MAX_ENTRIES} entries"),
            ));
        }
        let raw_path = entry
            .path()
            .map_err(|e| ApiError::new(400, format!("invalid context entry path: {e}")))?
            .to_string_lossy()
            .into_owned();
        let clean = sanitize_tar_path(&raw_path)?;
        let Some(clean) = clean else {
            continue;
        };
        if has_symlink_ancestor(&clean, &symlinks) {
            return Err(ApiError::new(
                400,
                format!("context entry {clean:?} traverses through an earlier symlink"),
            ));
        }
        let meta_cost = 512u64.saturating_add(clean.len() as u64);
        if total_unpacked.saturating_add(meta_cost) > MAX_UNPACKED_BYTES {
            return Err(ApiError::new(
                413,
                format!("build context unpacks past {MAX_UNPACKED_BYTES} bytes"),
            ));
        }
        *total_unpacked += meta_cost;
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
        match kind {
            tar::EntryType::Directory => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(mode);
                header.set_size(0);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                out.append_data(&mut header, &clean, std::io::empty())
                    .map_err(|e| ApiError::new(400, format!("context dir {clean}: {e}")))?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let room = MAX_UNPACKED_BYTES.saturating_sub(*total_unpacked);
                let mut data = Vec::new();
                (&mut entry)
                    .take(room.saturating_add(1))
                    .read_to_end(&mut data)
                    .map_err(|e| {
                        let code = if e.to_string().contains("exceeds size limit") {
                            413
                        } else {
                            400
                        };
                        ApiError::new(code, format!("reading context file {clean}: {e}"))
                    })?;
                if data.len() as u64 > room {
                    return Err(ApiError::new(
                        413,
                        format!("build context unpacks past {MAX_UNPACKED_BYTES} bytes"),
                    ));
                }
                *total_unpacked += data.len() as u64;
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(mode);
                header.set_size(data.len() as u64);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                out.append_data(&mut header, &clean, &data[..])
                    .map_err(|e| ApiError::new(400, format!("context file {clean}: {e}")))?;
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name()
                    .map_err(|e| ApiError::new(400, format!("context symlink {clean}: {e}")))?
                    .map(|l| l.to_string_lossy().into_owned())
                    .unwrap_or_default();
                validate_symlink_target(&clean, &target)?;
                let target_cost = target.len() as u64;
                if total_unpacked.saturating_add(target_cost) > MAX_UNPACKED_BYTES {
                    return Err(ApiError::new(
                        413,
                        format!("build context unpacks past {MAX_UNPACKED_BYTES} bytes"),
                    ));
                }
                *total_unpacked += target_cost;
                symlinks.insert(clean.clone());
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                out.append_link(&mut header, &clean, &target)
                    .map_err(|e| ApiError::new(400, format!("context symlink {clean}: {e}")))?;
            }
            tar::EntryType::Link => {
                let target = entry
                    .link_name()
                    .map_err(|e| ApiError::new(400, format!("context link {clean}: {e}")))?
                    .map(|l| l.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let target_clean = sanitize_tar_path(&target)?.ok_or_else(|| {
                    ApiError::new(400, format!("invalid hard link target {target:?}"))
                })?;
                if has_symlink_ancestor(&target_clean, &symlinks)
                    || symlinks.contains(&target_clean)
                {
                    return Err(ApiError::new(
                        400,
                        format!(
                            "context hard link {clean:?} targets symlink path {target_clean:?}"
                        ),
                    ));
                }
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Link);
                header.set_mode(mode);
                header.set_size(0);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                out.append_link(&mut header, &clean, &target_clean)
                    .map_err(|e| ApiError::new(400, format!("context link {clean}: {e}")))?;
            }
            tar::EntryType::XHeader
            | tar::EntryType::XGlobalHeader
            | tar::EntryType::GNULongName
            | tar::EntryType::GNULongLink => {}
            other => {
                return Err(ApiError::new(
                    400,
                    format!("unsupported entry type {other:?} in build context at {clean:?}"),
                ));
            }
        }
        if out.get_ref().len() as u64 > MAX_UNPACKED_BYTES {
            return Err(ApiError::new(
                413,
                format!("normalized build context exceeds {MAX_UNPACKED_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

/// Sanitize a tar archive path, refusing absolute paths, parent traversal
/// (`..`), drive letters, or NUL bytes. Returns `Ok(None)` for bare `.`.
fn sanitize_tar_path(raw: &str) -> Result<Option<String>, ApiError> {
    if raw.contains('\0') || raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ApiError::new(
            400,
            format!("context archive path {raw:?} escapes build root"),
        ));
    }
    let normalized = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(ApiError::new(
                    400,
                    format!("context archive path {raw:?} escapes build root"),
                ));
            }
            p if p.contains(':') && parts.is_empty() => {
                return Err(ApiError::new(
                    400,
                    format!("context archive path {raw:?} escapes build root"),
                ));
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// Ensure a symlink inside a build context cannot resolve outside the context root.
fn validate_symlink_target(link_path: &str, target: &str) -> Result<(), ApiError> {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return Err(ApiError::new(
            400,
            format!("context symlink {link_path:?} -> {target:?} escapes build root"),
        ));
    }
    let mut depth = link_path.split('/').count().saturating_sub(1);
    for comp in target.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err(ApiError::new(
                        400,
                        format!("context symlink {link_path:?} -> {target:?} escapes build root"),
                    ));
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

/// Lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn make_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn make_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let raw = make_tar(files);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn push_access_and_s3_upload_enforce_org_and_digest() {
        let store = ContextStore::new();
        let creds = store.issue_push_access("http://node:3980", "team:alpha", "alpha");
        let token = creds["sessionToken"].as_str().unwrap();
        let tar = make_tar(&[("app/main.py", b"print('hi')\n")]);
        let digest = sha256_hex(&tar);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-amz-security-token",
            HeaderValue::from_str(token).unwrap(),
        );
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_str(&digest).unwrap(),
        );

        // Wrong org is forbidden.
        let err = store
            .authenticate_s3(&headers, None, BUCKET, "beta")
            .unwrap_err();
        assert_eq!(err.status, 403);

        // Correct org authenticates to team:alpha.
        let team = store
            .authenticate_s3(&headers, None, BUCKET, "alpha")
            .unwrap();
        assert_eq!(team, "team:alpha");
        assert!(!store.has_ready(&team, "ctxhash1"));

        // Broken digest is rejected with 422.
        let mut bad_headers = headers.clone();
        bad_headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(
                "0000000000000000000000000000000000000000000000000000000000000000",
            ),
        );
        let err = store
            .put_s3(&team, "ctxhash1", &tar, &bad_headers)
            .unwrap_err();
        assert_eq!(err.status, 422);

        // Valid upload succeeds and is isolated from other teams.
        store.put_s3(&team, "ctxhash1", &tar, &headers).unwrap();
        assert!(store.has_ready("team:alpha", "ctxhash1"));
        assert!(!store.has_ready("team:beta", "ctxhash1"));

        let err = store
            .merge_contexts("team:beta", &["ctxhash1".into()])
            .unwrap_err();
        assert_eq!(err.status, 404);
        let (_, merged_sha) = store
            .merge_contexts("team:alpha", &["ctxhash1".into()])
            .unwrap();
        assert!(!merged_sha.is_empty());
    }

    #[test]
    fn v2_contexts_support_pending_put_direct_post_and_cross_team_denial() {
        let store = ContextStore::new();
        let tar_v1 = make_tar_gz(&[("hello.txt", b"v1")]);
        let tar_v2 = make_tar_gz(&[("hello.txt", b"v2")]);
        let sha_v1 = sha256_hex(&tar_v1);

        let slot = store
            .create_v2_pending("http://cp:4000", "team:a", Some(sha_v1.clone()))
            .unwrap();
        let id = slot["id"].as_str().unwrap().to_string();
        assert_eq!(slot["status"], "pending");

        // Team B cannot see or upload to Team A's slot.
        assert_eq!(store.get_v2("team:b", &id).unwrap_err().status, 404);
        assert_eq!(
            store
                .put_v2("team:b", &id, &tar_v1, &HeaderMap::new())
                .unwrap_err()
                .status,
            404
        );

        // Uploading wrong content fails digest check (422).
        assert_eq!(
            store
                .put_v2("team:a", &id, &tar_v2, &HeaderMap::new())
                .unwrap_err()
                .status,
            422
        );

        // Uploading matching content makes it ready.
        let done = store
            .put_v2("team:a", &id, &tar_v1, &HeaderMap::new())
            .unwrap();
        assert_eq!(done["status"], "ready");

        // Direct upload of v2 produces a different merged content hash.
        let direct = store
            .create_v2_direct("team:a", &tar_v2, &HeaderMap::new())
            .unwrap();
        let id2 = direct["id"].as_str().unwrap().to_string();
        let (_, hash1) = store
            .merge_contexts("team:a", std::slice::from_ref(&id))
            .unwrap();
        let (_, hash2) = store.merge_contexts("team:a", &[id2]).unwrap();
        assert_ne!(hash1, hash2);

        store.delete_v2("team:a", &id).unwrap();
        assert_eq!(store.get_v2("team:a", &id).unwrap_err().status, 404);
    }

    #[test]
    fn escaping_paths_and_symlinks_are_rejected() {
        // Parent traversal in path (crafted raw tar header since tar::Builder guards it).
        let mut raw = Vec::new();
        {
            let mut b = tar::Builder::new(&mut raw);
            let mut h = tar::Header::new_gnu();
            h.set_size(4);
            h.set_mode(0o644);
            b.append_data(&mut h, "safe.txt", &b"data"[..]).unwrap();
            b.finish().unwrap();
        }
        // Patch the header name to `../evil` and recompute checksum.
        let evil = b"../evil\0";
        raw[..evil.len()].copy_from_slice(evil);
        for b in &mut raw[148..156] {
            *b = b' ';
        }
        let sum: u32 = raw[..512].iter().map(|&b| u32::from(b)).sum();
        let cksum = format!("{sum:06o}\0 ");
        raw[148..156].copy_from_slice(cksum.as_bytes());
        assert_eq!(validate_and_normalize_tar(&raw).unwrap_err().status, 400);

        // Escaping symlink.
        let mut sym_tar = Vec::new();
        {
            let mut b = tar::Builder::new(&mut sym_tar);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "sub/link", "../../etc/passwd")
                .unwrap();
            b.finish().unwrap();
        }
        assert_eq!(
            validate_and_normalize_tar(&sym_tar).unwrap_err().status,
            400
        );

        // Chained symlink traversal (`a/b/up -> ../..`, then `a/b/up/escape -> ../../etc/passwd`).
        let mut chain_tar = Vec::new();
        {
            let mut b = tar::Builder::new(&mut chain_tar);
            let mut h1 = tar::Header::new_gnu();
            h1.set_entry_type(tar::EntryType::Symlink);
            h1.set_size(0);
            h1.set_mode(0o777);
            b.append_link(&mut h1, "a/b/up", "../..").unwrap();
            let mut h2 = tar::Header::new_gnu();
            h2.set_entry_type(tar::EntryType::Symlink);
            h2.set_size(0);
            h2.set_mode(0o777);
            b.append_link(&mut h2, "a/b/up/escape", "../../etc/passwd")
                .unwrap();
            b.finish().unwrap();
        }
        assert_eq!(
            validate_and_normalize_tar(&chain_tar).unwrap_err().status,
            400
        );
    }

    #[test]
    fn abandoned_uploads_expire_and_free_files() {
        let store = ContextStore::new();
        let tar = make_tar(&[("a.txt", b"abc")]);
        let created = store
            .create_v2_direct("team:a", &tar, &HeaderMap::new())
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let backing = store
            .inner
            .lock()
            .contexts
            .get(&("team:a".into(), id.clone()))
            .unwrap()
            .file
            .clone()
            .unwrap();
        assert!(backing.exists());
        store.sweep_at(Instant::now() + CONTEXT_TTL + Duration::from_secs(1));
        assert!(!backing.exists());
        assert_eq!(store.get_v2("team:a", &id).unwrap_err().status, 404);
    }
}
