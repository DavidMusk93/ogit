//! Git LFS server (batch basic transfer + object PUT/GET + verify + lock stubs).
//!
//! Why: `git lfs` aborts the *entire* push when the batch endpoint is missing —
//! the refs never reach receive-pack. Without this module a repo that tracks a
//! single large blob cannot be mirrored at all, and the only workaround is
//! `GIT_LFS_SKIP_PUSH=1 --no-verify`, which silently drops the content.
//!
//! Storage layout (deliberately outside the bare repo prefix so that a clone
//! never has to materialize LFS content, and `git gc` never sees it):
//!
//! ```text
//! ostore: <prefix>/_lfs/<repo>/<oid[0:2]>/<oid[2:4]>/<oid>
//! ```
//!
//! Objects are content-addressed: the oid *is* the sha256 of the bytes, so the
//! upload path hashes while streaming and refuses a mismatch instead of
//! trusting the client's Content-Length.

use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::error::ApiResult;
use crate::routes::authed;

const LFS_MEDIA: &str = "application/vnd.git-lfs+json";
const DEFAULT_MAX_OBJECT: u64 = 8 * 1024 * 1024 * 1024;

/// `<prefix>/_lfs/<repo>` — the directory holding one repo's LFS objects.
pub fn repo_prefix(store_prefix: &str, name: &str) -> String {
    format!("{store_prefix}/_lfs/{name}")
}

/// Object path relative to the ostore root (2-level shard + full oid).
pub fn object_rel(store_prefix: &str, name: &str, oid: &str) -> String {
    format!(
        "{}/{}/{}/{}",
        repo_prefix(store_prefix, name),
        &oid[0..2],
        &oid[2..4],
        oid
    )
}

fn valid_oid(oid: &str) -> bool {
    oid.len() == 64
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn lfs_json(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, axum::Json(body)).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(LFS_MEDIA),
    );
    // Batch responses deliberately carry the caller's own Authorization back in
    // the action header (old clients have no other way to authenticate object
    // requests), so such a body must never be cached by a proxy or the browser.
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    resp
}

fn lfs_error(status: StatusCode, code: &str, message: &str) -> Response {
    lfs_json(status, json!({ "message": message, "code": code }))
}

/// Public origin for action hrefs, derived from the incoming request so the
/// same code works through the Cloudflare tunnel, a plain port, or an SSH
/// loopback forward. `OGIT_PUBLIC_URL` overrides it when behind an exotic
/// proxy that does not set Host/X-Forwarded-Proto.
fn public_base(st: &AppState, headers: &HeaderMap) -> String {
    if let Ok(v) = std::env::var("OGIT_PUBLIC_URL") {
        let v = v.trim().trim_end_matches('/');
        if !v.is_empty() {
            return format!("{v}{}", st.cfg.base_path);
        }
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1")
        .to_string();
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or(v).trim().to_string())
        .unwrap_or_else(|| "http".to_string());
    format!("{scheme}://{host}{}", st.cfg.base_path)
}

#[derive(Deserialize)]
struct BatchReq {
    operation: String,
    #[serde(default)]
    objects: Vec<BatchObj>,
    #[serde(default)]
    transfers: Vec<String>,
}

#[derive(Deserialize, Clone)]
struct BatchObj {
    oid: String,
    size: u64,
}

#[derive(Deserialize)]
struct VerifyReq {
    oid: String,
    #[serde(default)]
    size: u64,
}

/// Dispatch everything under `/<repo>.git/info/lfs/…`.
/// `segs` are decoded path segments following `info/lfs`.
pub async fn dispatch(
    st: &AppState,
    name: &str,
    segs: &[String],
    method: &axum::http::Method,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let seg: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    match (method.as_str(), seg.as_slice()) {
        ("POST", ["objects", "batch"]) => batch(st, name, headers, body).await,
        ("PUT", ["objects", oid]) => put_object(st, name, oid, headers, body).await,
        ("GET", ["objects", oid]) => get_object(st, name, oid, headers).await,
        ("POST", ["verify"]) => verify(st, name, headers, body).await,
        // Locking is NOT implemented. Advertise that honestly with 501 so
        // clients disable `lfs.locksverify` instead of believing that
        // `git lfs lock` protects anything.
        ("POST", ["locks", "verify"])
        | ("GET", ["locks"])
        | ("POST", ["locks"])
        | ("POST", ["locks", "unlock"]) => lfs_error(
            StatusCode::NOT_IMPLEMENTED,
            "NOT_IMPLEMENTED",
            "file locking is not supported by ogit",
        ),
        _ => lfs_error(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "unknown LFS endpoint (supported: objects/batch, objects/{oid}, verify, locks)",
        ),
    }
}

async fn repo_public(st: &AppState, name: &str) -> bool {
    st.store
        .get_meta(&st.cfg.ostore_prefix, name)
        .await
        .ok()
        .flatten()
        .map(|m| m.is_public())
        .unwrap_or(false)
}

async fn can_read(st: &AppState, name: &str, headers: &HeaderMap) -> bool {
    if authed(st, headers).await {
        return true;
    }
    repo_public(st, name).await
}

async fn batch(st: &AppState, name: &str, headers: &HeaderMap, body: Body) -> Response {
    let started = Instant::now();
    let raw = match read_body_limited(body, 4 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return lfs_error(e.0, &e.1, &e.2),
    };
    let req: BatchReq = match serde_json::from_slice(&raw) {
        Ok(r) => r,
        Err(e) => {
            return lfs_error(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                &format!("bad batch request: {e}"),
            )
        }
    };
    // We only implement the "basic" transfer adapter. Clients are required to
    // list what they support; if they cannot read our response, say so instead
    // of silently returning actions they will never understand.
    if !req.transfers.is_empty()
        && !req.transfers.iter().any(|t| t.eq_ignore_ascii_case("basic"))
    {
        return lfs_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "UNSUPPORTED_TRANSFER",
            &format!(
                "only the 'basic' transfer adapter is supported; client offered {:?}",
                req.transfers
            ),
        );
    }
    let upload = match req.operation.as_str() {
        "upload" => true,
        "download" => false,
        other => {
            return lfs_error(
                StatusCode::BAD_REQUEST,
                "INVALID_OPERATION",
                &format!("unsupported operation: {other}"),
            )
        }
    };
    // Writes always need credentials; anonymous reads are fine for public repos.
    if upload && !authed(st, headers).await {
        st.metrics.auth_denied.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return lfs_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required for LFS upload",
        );
    }
    if !upload && !can_read(st, name, headers).await {
        st.metrics.auth_denied.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return lfs_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required to download LFS objects",
        );
    }
    if upload {
        st.metrics
            .lfs_batch_upload
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    } else {
        st.metrics
            .lfs_batch_download
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    let base = public_base(st, headers);
    // Older clients (e.g. git-lfs 2.7.x) do NOT resend credentials on the
    // object GET/PUT/verify calls: they only attach what the batch response
    // tells them to. The LFS spec's `header` field exists for exactly this.
    // We echo back *the caller's own* Authorization value (never anyone
    // else's), so the object request carries the same credential it just
    // authenticated the batch call with.
    let auth_header: Option<serde_json::Value> = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| json!({ "Authorization": v }));
    let mut out = Vec::with_capacity(req.objects.len());
    for obj in &req.objects {
        if !valid_oid(&obj.oid) {
            out.push(json!({
                "oid": obj.oid,
                "size": obj.size,
                "error": { "code": 422, "message": "oid must be a 64-char lowercase sha256" },
            }));
            continue;
        }
        let rel = object_rel(&st.cfg.ostore_prefix, name, &obj.oid);
        let exists = match st.store.head_size(&rel).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e.message, repo = %name, "lfs head failed");
                out.push(json!({
                    "oid": obj.oid,
                    "size": obj.size,
                    "error": { "code": 500, "message": "storage unavailable" },
                }));
                continue;
            }
        };
        let href = format!("{base}/{name}.git/info/lfs/objects/{}", obj.oid);
        let entry = match (upload, exists) {
            // Upload of an object we already hold: no actions = "already there".
            (true, Some(sz)) => json!({ "oid": obj.oid, "size": sz, "actions": {} }),
            (true, None) => {
                let mut upload = json!({ "href": href, "expires_in": 3600 });
                let mut verify = json!({
                    "href": format!("{base}/{name}.git/info/lfs/verify"),
                    "expires_in": 3600,
                });
                if let Some(h) = &auth_header {
                    upload["header"] = h.clone();
                    verify["header"] = h.clone();
                }
                json!({
                    "oid": obj.oid,
                    "size": obj.size,
                    "authenticated": true,
                    "actions": { "upload": upload, "verify": verify },
                })
            }
            (false, Some(sz)) => {
                let mut download = json!({ "href": href, "expires_in": 3600 });
                if let Some(h) = &auth_header {
                    download["header"] = h.clone();
                }
                json!({
                    "oid": obj.oid,
                    "size": sz,
                    "authenticated": true,
                    "actions": { "download": download },
                })
            }
            (false, None) => json!({
                "oid": obj.oid,
                "size": obj.size,
                "error": { "code": 404, "message": "object not found on server" },
            }),
        };
        out.push(entry);
    }
    tracing::info!(
        repo = %name,
        operation = req.operation.as_str(),
        objects = req.objects.len(),
        ms = started.elapsed().as_millis() as u64,
        "lfs batch"
    );
    lfs_json(
        StatusCode::OK,
        json!({ "transfer": "basic", "objects": out }),
    )
}

async fn put_object(
    st: &AppState,
    name: &str,
    oid: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if !authed(st, headers).await {
        st.metrics
            .auth_denied
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            repo = %name,
            "LFS object request without credentials (old clients need the batch 'header' field; returning 401)"
        );
        return lfs_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required (older git-lfs builds must use the header from the batch response)",
        );
    }
    if !valid_oid(oid) {
        return lfs_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_OID",
            "oid must be a 64-char lowercase sha256",
        );
    }
    let limit = std::env::var("OGIT_LFS_MAX_OBJECT_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_OBJECT);
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        if cl > limit {
            return lfs_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "TOO_LARGE",
                &format!("object of {cl} bytes exceeds the {limit}-byte limit"),
            );
        }
    }

    let tmp_dir = st.cfg.cache_root.join(".lfs-tmp");
    if let Err(e) = tokio::fs::create_dir_all(&tmp_dir).await {
        return lfs_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            &format!("cannot create temp dir: {e}"),
        );
    }
    let tmp = tmp_dir.join(format!("{}-{oid}", std::process::id()));
    let started = Instant::now();
    let mut file = match tokio::fs::File::create(&tmp).await {
        Ok(f) => f,
        Err(e) => {
            return lfs_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                &format!("cannot open temp file: {e}"),
            )
        }
    };
    let mut hasher = sha2::Sha256::new();
    let mut total = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return lfs_error(
                    StatusCode::BAD_REQUEST,
                    "BAD_BODY",
                    &format!("upload stream error: {e}"),
                );
            }
        };
        total += chunk.len() as u64;
        if total > limit {
            let _ = tokio::fs::remove_file(&tmp).await;
            return lfs_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "TOO_LARGE",
                &format!("object exceeds the {limit}-byte limit"),
            );
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return lfs_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                &format!("cannot write temp file: {e}"),
            );
        }
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return lfs_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
            &format!("cannot flush temp file: {e}"),
        );
    }
    drop(file);

    let got = hex::encode(hasher.finalize());
    if got != oid {
        let _ = tokio::fs::remove_file(&tmp).await;
        st.metrics
            .lfs_upload_failed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return lfs_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "HASH_MISMATCH",
            &format!("content hashed to {got}, expected {oid}"),
        );
    }

    let rel = object_rel(&st.cfg.ostore_prefix, name, oid);
    let res = st.store.put_file(&rel, &tmp, oid).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    match res {
        Ok(()) => {
            st.metrics
                .lfs_upload_ok
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            st.metrics
                .lfs_upload_bytes
                .fetch_add(total, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                repo = %name, oid = %oid, bytes = total,
                ms = started.elapsed().as_millis() as u64,
                "lfs upload ok"
            );
            (StatusCode::OK, ()).into_response()
        }
        Err(e) => {
            st.metrics
                .lfs_upload_failed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::error!(repo = %name, oid = %oid, error = %e.message, "lfs upload failed");
            lfs_error(StatusCode::INTERNAL_SERVER_ERROR, &e.code, &e.message)
        }
    }
}

async fn get_object(st: &AppState, name: &str, oid: &str, headers: &HeaderMap) -> Response {
    if !can_read(st, name, headers).await {
        st.metrics
            .auth_denied
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            repo = %name,
            "LFS object request without credentials (old clients need the batch 'header' field; returning 401)"
        );
        return lfs_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required (older git-lfs builds must use the header from the batch response)",
        );
    }
    if !valid_oid(oid) {
        return lfs_error(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_OID", "bad oid");
    }
    let rel = object_rel(&st.cfg.ostore_prefix, name, oid);
    match st.store.get_stream(&rel).await {
        Ok(Some((size, body))) => {
            st.metrics
                .lfs_download_ok
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            st.metrics
                .lfs_download_bytes
                .fetch_add(size, std::sync::atomic::Ordering::Relaxed);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, size)
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(None) => lfs_error(StatusCode::NOT_FOUND, "NOT_FOUND", "object not found"),
        Err(e) => {
            tracing::error!(repo = %name, oid = %oid, error = %e.message, "lfs get failed");
            lfs_error(StatusCode::INTERNAL_SERVER_ERROR, &e.code, &e.message)
        }
    }
}

async fn verify(st: &AppState, name: &str, headers: &HeaderMap, body: Body) -> Response {
    if !authed(st, headers).await {
        st.metrics
            .auth_denied
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            repo = %name,
            "LFS object request without credentials (old clients need the batch 'header' field; returning 401)"
        );
        return lfs_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "authentication required (older git-lfs builds must use the header from the batch response)",
        );
    }
    let raw = match read_body_limited(body, 64 * 1024).await {
        Ok(b) => b,
        Err(e) => return lfs_error(e.0, &e.1, &e.2),
    };
    let req: VerifyReq = match serde_json::from_slice(&raw) {
        Ok(r) => r,
        Err(e) => {
            return lfs_error(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                &format!("bad verify request: {e}"),
            )
        }
    };
    if !valid_oid(&req.oid) {
        return lfs_error(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_OID", "bad oid");
    }
    let rel = object_rel(&st.cfg.ostore_prefix, name, &req.oid);
    match st.store.head_size(&rel).await {
        Ok(Some(size)) => {
            if req.size != 0 && size != req.size {
                return lfs_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "SIZE_MISMATCH",
                    &format!("stored size {size} != claimed {}", req.size),
                );
            }
            (StatusCode::OK, ()).into_response()
        }
        Ok(None) => lfs_error(StatusCode::NOT_FOUND, "NOT_FOUND", "object not found"),
        Err(e) => lfs_error(StatusCode::INTERNAL_SERVER_ERROR, &e.code, &e.message),
    }
}

async fn read_body_limited(body: Body, limit: u64) -> Result<Vec<u8>, (StatusCode, String, String)> {
    let mut out = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                "BAD_BODY".to_string(),
                format!("body stream error: {e}"),
            )
        })?;
        if out.len() as u64 + chunk.len() as u64 > limit {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "TOO_LARGE".to_string(),
                format!("request body exceeds {limit} bytes"),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Repo-facing LFS stats for the health endpoint (best effort: derived from
/// the object listing so it also reports objects uploaded by other clients).
pub async fn stats(st: &AppState, name: &str) -> ApiResult<(u64, u64)> {
    let prefix = repo_prefix(&st.cfg.ostore_prefix, name);
    let files = st.store.list_files(&prefix).await?;
    let bytes: u64 = files.values().map(|(size, _)| *size).sum();
    Ok((files.len() as u64, bytes))
}

/// Delete every LFS object of a repo (called on repo delete).
pub async fn purge(st: &AppState, name: &str) -> ApiResult<()> {
    let prefix = repo_prefix(&st.cfg.ostore_prefix, name);
    st.store.delete_dir_recursive(&prefix).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oid_validation() {
        assert!(valid_oid(
            "2284bafb7863a23411b19874d216e237964d4b32dd9beb6807fa8b2d84570961"
        ));
        assert!(!valid_oid(
            "2284BAFB7863A23411B19874D216E237964D4B32DD9BEB6807FA8B2D84570961"
        ));
        assert!(!valid_oid("abc"));
        assert!(!valid_oid(
            "2284bafb7863a23411b19874d216e237964d4b32dd9beb6807fa8b2d8457096z"
        ));
    }

    #[test]
    fn object_layout_is_sharded() {
        let rel = object_rel(
            "git",
            "demo",
            "2284bafb7863a23411b19874d216e237964d4b32dd9beb6807fa8b2d84570961",
        );
        assert_eq!(
            rel,
            "git/_lfs/demo/22/84/2284bafb7863a23411b19874d216e237964d4b32dd9beb6807fa8b2d84570961"
        );
        assert_eq!(repo_prefix("git", "demo"), "git/_lfs/demo");
    }
}
