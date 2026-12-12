//! HTTP API + Git Smart HTTP dispatch + SPA fallback.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::gitx;
use crate::intel;
use crate::pidx;
use crate::lfs;
use crate::metrics;
use crate::store::RepoMeta;
use crate::sync::lock_repo;
use crate::ui;

// ------------------------------------------------------------------- auth

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// All credential candidates carried by a request: Bearer, X-Ogit-Token,
/// HTTP Basic (either field, so `https://<token>@host` and
/// `https://ogit:<token>@host` both work for git clients), and the
/// `ogit_sess` cookie set at OTP login.
pub fn candidate_tokens(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(v) = headers.get("x-ogit-token") {
        if let Ok(s) = v.to_str() {
            out.push(s.trim().to_string());
        }
    }
    if let Some(v) = headers.get(header::AUTHORIZATION) {
        if let Ok(s) = v.to_str() {
            if let Some(t) = s.strip_prefix("Bearer ") {
                out.push(t.trim().to_string());
            } else if let Some(b64) = s.strip_prefix("Basic ") {
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                    if let Ok(text) = String::from_utf8(decoded) {
                        if let Some((user, pass)) = text.split_once(':') {
                            out.push(user.to_string());
                            out.push(pass.to_string());
                        } else {
                            out.push(text);
                        }
                    }
                }
            }
        }
    }
    if let Some(v) = headers.get(header::COOKIE) {
        if let Ok(s) = v.to_str() {
            for part in s.split(';') {
                let part = part.trim();
                if let Some(val) = part.strip_prefix("ogit_sess=") {
                    out.push(val.trim().to_string());
                }
            }
        }
    }
    out
}

pub struct AuthInfo {
    pub via: &'static str,
    pub expires_at: Option<u64>,
}

/// Resolve request credentials: OTP-issued session first, then the legacy
/// static token (unless OGIT_DISABLE_STATIC_TOKEN=1).
pub async fn resolve_auth(st: &AppState, headers: &HeaderMap) -> Option<AuthInfo> {
    for cand in candidate_tokens(headers) {
        if let Some(exp) = st.auth.verify_session(&cand).await {
            return Some(AuthInfo {
                via: "otp-session",
                expires_at: Some(exp),
            });
        }
        if !st.cfg.disable_static_token && ct_eq(cand.as_bytes(), st.cfg.token.as_bytes()) {
            return Some(AuthInfo {
                via: "static-token",
                expires_at: None,
            });
        }
    }
    None
}

pub async fn authed(st: &AppState, headers: &HeaderMap) -> bool {
    resolve_auth(st, headers).await.is_some()
}

async fn require_auth(st: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    if authed(st, headers).await {
        Ok(())
    } else {
        Err(ApiError::unauthorized(
            "authentication required: OTP session (POST /api/auth/login) or token",
        ))
    }
}

pub fn client_ip(headers: &HeaderMap) -> String {
    if let Some(v) = headers.get("cf-connecting-ip") {
        if let Ok(s) = v.to_str() {
            return s.trim().to_string();
        }
    }
    if let Some(v) = headers.get("x-forwarded-for") {
        if let Ok(s) = v.to_str() {
            if let Some(first) = s.split(',').next() {
                return first.trim().to_string();
            }
        }
    }
    "unknown".to_string()
}

fn basic_challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"ogit\""),
            ),
            (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
        ],
        "authentication required\n",
    )
        .into_response()
}

// ---------------------------------------------------------------- helpers

fn clean_name(raw: &str) -> ApiResult<String> {
    let stripped = raw.strip_suffix(".git").unwrap_or(raw);
    if gitx::valid_repo_name(stripped) {
        Ok(stripped.to_string())
    } else {
        Err(ApiError::bad_path(format!("invalid repository name: {raw:?}")))
    }
}

fn clone_url(st: &AppState, name: &str) -> String {
    format!("{}/{}.git", st.cfg.base_path, name)
}

/// Load meta (synthesizing a private one for bare-only legacy repos).
/// Returns Ok(None) when the repository does not exist at all.
async fn load_meta(st: &AppState, name: &str) -> ApiResult<Option<RepoMeta>> {
    if let Some(m) = st.store.get_meta(&st.cfg.ostore_prefix, name).await? {
        return Ok(Some(m));
    }
    if st.sync.repo_exists_remote(name).await? {
        let now = chrono::Utc::now();
        return Ok(Some(RepoMeta {
            name: name.to_string(),
            description: String::new(),
            visibility: "private".to_string(),
            created_at: now,
            updated_at: now,
            default_branch: String::new(),
        }));
    }
    Ok(None)
}

/// Read-access gate for API (JSON errors). Caller holds no lock yet.
async fn readable_meta(
    st: &AppState,
    name: &str,
    headers: &HeaderMap,
) -> ApiResult<(RepoMeta, bool)> {
    let meta = match load_meta(st, name).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {name}"))),
    };
    let authed = authed(&st, headers).await;
    if !meta.is_public() && !authed {
        return Err(ApiError::unauthorized(
            "this repository is private; provide the ogit token",
        ));
    }
    Ok((meta, authed))
}

fn meta_json(st: &AppState, meta: &RepoMeta, extra: Value) -> Value {
    let mut base = json!({
        "name": meta.name,
        "description": meta.description,
        "visibility": meta.visibility,
        "created_at": meta.created_at,
        "updated_at": meta.updated_at,
        "default_branch": meta.default_branch,
        "clone_url": clone_url(st, &meta.name),
    });
    if let (Some(a), Some(b)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
    base
}

// ------------------------------------------------------------------- API

pub async fn healthz(State(st): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "ogit",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": st.started.elapsed().as_secs(),
        "base_path": st.cfg.base_path,
        "storage_prefix": st.cfg.ostore_prefix,
        "otp_enabled": true,
        "static_token_enabled": !st.cfg.disable_static_token,
    }))
}

pub async fn whoami(State(st): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let info = resolve_auth(&st, &headers).await;
    Json(json!({
        "authed": info.is_some(),
        "via": info.as_ref().map(|i| i.via),
        "expires_at": info.as_ref().and_then(|i| i.expires_at).map(|exp| {
            chrono::DateTime::<chrono::Utc>::from_timestamp(exp as i64, 0)
                .map(|d| d.to_rfc3339())
        }),
        "otp_enabled": true,
        "static_token_enabled": !st.cfg.disable_static_token,
    }))
}

#[derive(Deserialize)]
pub struct LoginReq {
    pub code: String,
}

fn session_cookie(st: &AppState, token: &str, max_age: u64, secure: bool) -> String {
    let path = if st.cfg.base_path.is_empty() {
        "/".to_string()
    } else {
        format!("{}/", st.cfg.base_path)
    };
    format!(
        "ogit_sess={token}; Path={path}; Max-Age={max_age}; SameSite=Lax; HttpOnly{}",
        if secure { "; Secure" } else { "" }
    )
}

fn is_secure_request(headers: &HeaderMap, uri: &Uri) -> bool {
    uri.scheme_str() == Some("https")
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim() == "https")
            .unwrap_or(false)
}

/// POST /api/auth/login — verify a 6-digit Authenticator OTP (replay- and
/// rate-limit-protected) and issue a 14-day session token.
pub async fn auth_login(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Json(req): Json<LoginReq>,
) -> Response {
    let ip = client_ip(&headers);
    match st.auth.login(&req.code, &ip).await {
        Ok((token, exp)) => {
            let secure = is_secure_request(&headers, &uri);
            let mut resp = Json(json!({
                "status": "ok",
                "token": token,
                "via": "otp-session",
                "expires_at": chrono::DateTime::<chrono::Utc>::from_timestamp(exp as i64, 0)
                    .map(|d| d.to_rfc3339()),
                "expires_in_days": 14,
            }))
            .into_response();
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&session_cookie(
                &st,
                &token,
                crate::auth_otp::SESSION_TTL_SECS,
                secure,
            )) {
                h.insert(header::SET_COOKIE, v);
            }
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Err(crate::auth_otp::LoginError::RateLimited(secs)) => {
            tracing::warn!(ip = %ip, retry_after_secs = secs, "otp login rate limited");
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": format!("too many failed attempts; retry in {secs}s"),
                    "code": "RATE_LIMITED",
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(secs));
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            resp
        }
        Err(crate::auth_otp::LoginError::Invalid) => {
            tracing::warn!(ip = %ip, "otp login failed");
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "invalid or already-used one-time code",
                    "code": "INVALID_OTP",
                })),
            )
                .into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            resp
        }
    }
}

/// POST /api/auth/logout — revoke the presented session (if any).
pub async fn auth_logout(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    for cand in candidate_tokens(&headers) {
        st.auth.revoke_session(&cand).await;
    }
    let secure = is_secure_request(&headers, &uri);
    let mut resp = Json(json!({ "status": "logged_out" })).into_response();
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&session_cookie(&st, "", 0, secure)) {
        h.insert(header::SET_COOKIE, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// GET /api/auth/verify — whoami alias with the same shape.
pub async fn auth_verify(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Json<Value> {
    whoami(State(st), headers).await
}

pub async fn help(State(st): State<AppState>) -> Json<Value> {
    let base = &st.cfg.base_path;
    Json(json!({
        "service": "ogit",
        "description": "Git hosting over ostore. Bare repositories live as ostore objects under <prefix>/<name>.git/; clone/push use Git Smart HTTP.",
        "clone_url_template": format!("https://<host>{base}/<repo>.git"),
        "auth": "Primary: Authenticator OTP (POST /api/auth/login {code}) issues a 14-day session token usable as Bearer / X-Ogit-Token / HTTP Basic password for git. Legacy static token accepted unless OGIT_DISABLE_STATIC_TOKEN=1. Public repos: anonymous read; writes always need auth.",
        "storage_layout": {
            "bare_repo": format!("{}/<name>.git/** (objects, refs, HEAD, packed-refs)", st.cfg.ostore_prefix),
            "meta": format!("{}/<name>.meta.json", st.cfg.ostore_prefix),
        },
        "endpoints": [
            "GET  /healthz",
            "GET  /api/whoami",
            "POST /api/auth/login {code} (OTP → 14-day session token)",
            "POST /api/auth/logout",
            "GET  /api/auth/verify",
            "GET  /api/help",
            "GET  /api/repos",
            "POST /api/repos {name,description?,visibility?,default_branch?,init_readme?}",
            "GET  /api/repos/{name}",
            "PATCH /api/repos/{name} {description?,visibility?}",
            "POST /api/repos/{name}/rename {new_name}",
            "DELETE /api/repos/{name}",
            "GET  /api/repos/{name}/tree?ref=&path=",
            "GET  /api/repos/{name}/blob?ref=&path=",
            "GET  /api/repos/{name}/raw?ref=&path=&download=",
            "GET  /api/repos/{name}/commits?ref=&limit=&skip=",
            "GET  /api/repos/{name}/commits/{sha}",
            "GET  /api/repos/{name}/branches",
            "POST /api/repos/{name}/upload (multipart files[], path?, branch?, message?, author_name?, author_email?, remove?)",
            "POST /api/repos/{name}/gc",
            "POST /api/import {url,name?,visibility?,description?}",
            "GET/POST /{name}.git/* (Git Smart HTTP via git http-backend)",
        ],
    }))
}

pub async fn list_repos(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let authed = authed(&st, &headers).await;
    let prefix = st.cfg.ostore_prefix.clone();
    let top = st.store.list_top(&prefix).await?;
    let mut names: Vec<String> = Vec::new();
    for (name, kind) in &top {
        if kind == "dir" {
            if let Some(n) = name.strip_suffix(".git") {
                names.push(n.to_string());
            }
        } else if let Some(n) = name.strip_suffix(".meta.json") {
            names.push(n.to_string());
        }
    }
    names.sort();
    names.dedup();
    let mut repos = Vec::new();
    for name in names {
        if !gitx::valid_repo_name(&name) {
            continue;
        }
        let meta = match st.store.get_meta(&prefix, &name).await? {
            Some(m) => m,
            None => RepoMeta {
                name: name.clone(),
                description: String::new(),
                visibility: "private".to_string(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                default_branch: String::new(),
            },
        };
        if !meta.is_public() && !authed {
            continue;
        }
        let files = st
            .store
            .list_files(&st.sync.bare_prefix(&name))
            .await
            .unwrap_or_default();
        let size: u64 = files.values().map(|(s, _)| *s).sum();
        repos.push(meta_json(
            &st,
            &meta,
            json!({ "size_bytes": size }),
        ));
    }
    repos.sort_by(|a, b| {
        let ka = a["updated_at"].as_str().unwrap_or("");
        let kb = b["updated_at"].as_str().unwrap_or("");
        kb.cmp(ka)
    });
    Ok(Json(json!({ "repos": repos, "authed": authed })))
}


#[derive(Deserialize)]
pub struct CreateReq {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub init_readme: bool,
}

fn check_visibility(v: &str) -> ApiResult<String> {
    match v {
        "public" | "private" => Ok(v.to_string()),
        _ => Err(ApiError::bad_request(
            "INVALID_VISIBILITY",
            "visibility must be \"public\" or \"private\"",
        )),
    }
}

pub async fn create_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&req.name)?;
    let visibility = check_visibility(req.visibility.as_deref().unwrap_or("private"))?;
    let default_branch = req
        .default_branch
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string();
    if !gitx::valid_refname(&default_branch) {
        return Err(ApiError::bad_request(
            "INVALID_REF",
            format!("invalid default branch: {default_branch}"),
        ));
    }
    let _guard = lock_repo(&st.locks, &name).await;
    if load_meta(&st, &name).await?.is_some() {
        return Err(ApiError::conflict(
            "REPO_EXISTS",
            format!("repository {name} already exists"),
        ));
    }
    let bare = st.sync.bare_dir(&name);
    if bare.exists() {
        let _ = tokio::fs::remove_dir_all(&bare).await;
    }
    gitx::create_bare(&st.cfg.git_bin, &bare, &default_branch).await?;
    gitx::ensure_receive_config(
        &st.cfg.git_bin,
        &bare,
        st.cfg.accept_shallow_push,
        st.cfg.deny_non_fast_forward,
    )
    .await?;
    st.sync.sync_out(&name).await?;
    let mut meta = RepoMeta::new(
        &name,
        req.description.clone().unwrap_or_default(),
        visibility,
        default_branch.clone(),
    );
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;

    if req.init_readme {
        let content = format!(
            "# {name}\n\n{}\n\nCreated with ogit. Clone with:\n\n`git clone {}`\n",
            meta.description,
            clone_url(&st, &name)
        );
        let tmp_file = incoming_temp(&st, "README.md", content.as_bytes()).await?;
        let sha = gitx::commit_files(
            &st.cfg.git_bin,
            &st.cfg.cache_root,
            &bare,
            &default_branch,
            &gitx::CommitFilesOpts {
                branch: default_branch.clone(),
                target_path: String::new(),
                message: "Initial commit".to_string(),
                author_name: st.cfg.upload_author_name.clone(),
                author_email: st.cfg.upload_author_email.clone(),
                removals: vec![],
                incoming: vec![(tmp_file.clone(), "README.md".to_string())],
            },
        )
        .await;
        let _ = tokio::fs::remove_file(&tmp_file).await;
        sha?;
        st.sync.sync_out(&name).await?;
        meta.touch();
        st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    }
    Ok((StatusCode::CREATED, Json(meta_json(&st, &meta, json!({})))))
}

pub async fn get_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    let (meta, _authed) = readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let refs = gitx::refs_json(&st.cfg.git_bin, &bare).await?;
    let mut meta = meta;
    if !refs["default_branch"].as_str().unwrap_or("").is_empty() {
        meta.default_branch = refs["default_branch"].as_str().unwrap().to_string();
    }
    // Total stored size (remote authoritative) for the repo header strip.
    let size_bytes: u64 = st
        .store
        .list_files(&st.sync.bare_prefix(&name))
        .await
        .unwrap_or_default()
        .values()
        .map(|(s, _)| *s)
        .sum();
    let mut refs = refs;
    if let Some(obj) = refs.as_object_mut() {
        obj.insert("size_bytes".to_string(), json!(size_bytes));
    }
    Ok(Json(meta_json(&st, &meta, refs)))
}

#[derive(Deserialize)]
pub struct PatchReq {
    pub description: Option<String>,
    pub visibility: Option<String>,
    pub default_branch: Option<String>,
}

pub async fn patch_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<PatchReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = match load_meta(&st, &name).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {name}"))),
    };
    if let Some(d) = req.description {
        meta.description = d;
    }
    if let Some(v) = &req.visibility {
        meta.visibility = check_visibility(v)?;
    }
    if let Some(ref db) = req.default_branch {
        let db = db.trim();
        if !db.is_empty() {
            st.sync.sync_in(&name).await?;
            let bare = st.sync.bare_dir(&name);
            gitx::set_default_branch(&st.cfg.git_bin, &bare, db).await?;
            st.sync.sync_out(&name).await?;
            meta.default_branch = db.to_string();
        }
    }
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(meta_json(&st, &meta, json!({}))))
}

#[derive(Deserialize)]
pub struct RenameReq {
    pub new_name: String,
}

pub async fn rename_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<RenameReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let old = clean_name(&name)?;
    let new = clean_name(&req.new_name)?;
    if old == new {
        let meta = load_meta(&st, &old)
            .await?
            .ok_or_else(|| ApiError::not_found(&old))?;
        return Ok(Json(meta_json(&st, &meta, json!({}))));
    }
    // Lock in name order to avoid AB-BA deadlock between opposite renames.
    let (first, second) = if old < new {
        (old.clone(), new.clone())
    } else {
        (new.clone(), old.clone())
    };
    let _g1 = lock_repo(&st.locks, &first).await;
    let _g2 = lock_repo(&st.locks, &second).await;
    let mut meta = match load_meta(&st, &old).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {old}"))),
    };
    if load_meta(&st, &new).await?.is_some() {
        return Err(ApiError::conflict(
            "REPO_EXISTS",
            format!("repository {new} already exists"),
        ));
    }
    st.store
        .move_obj(&st.sync.bare_prefix(&old), &st.sync.bare_prefix(&new))
        .await?;
    meta.name = new.clone();
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    st.store.delete_meta(&st.cfg.ostore_prefix, &old).await?;
    st.sync.purge_local(&old).await?;
    st.sync.purge_local(&new).await?;
    Ok(Json(meta_json(&st, &meta, json!({}))))
}

pub async fn delete_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    if load_meta(&st, &name).await?.is_none() {
        return Err(ApiError::not_found(&format!("repository {name}")));
    }
    st.store
        .delete_dir_recursive(&st.sync.bare_prefix(&name))
        .await?;
    // LFS objects live outside the bare prefix, so they need their own sweep.
    lfs::purge(&st, &name).await?;
    st.store.delete_meta(&st.cfg.ostore_prefix, &name).await?;
    st.sync.purge_local(&name).await?;
    Ok(Json(json!({ "deleted": name })))
}

#[derive(Deserialize, Default)]
pub struct TreeQuery {
    pub r#ref: Option<String>,
    pub path: Option<String>,
}

pub async fn tree(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<TreeQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let out = gitx::tree_json(&st.cfg.git_bin, &bare, rev, q.path.as_deref().unwrap_or("")).await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct BlobQuery {
    pub r#ref: Option<String>,
    pub path: String,
}

pub async fn blob(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<BlobQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let out = gitx::blob_json(&st.cfg.git_bin, &bare, rev, &q.path).await?;
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct RawQuery {
    pub r#ref: Option<String>,
    pub path: String,
    pub download: Option<String>,
}

fn content_type_for(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    }
}

pub async fn raw(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RawQuery>,
) -> ApiResult<Response> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let (body, size) = gitx::raw_stream(&st.cfg.git_bin, &bare, rev, &q.path).await?;
    let mut resp = Response::new(body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type_for(&q.path)),
    );
    resp.headers_mut().insert(header::CONTENT_LENGTH, size.into());
    if matches!(q.download.as_deref(), Some("1") | Some("true")) {
        let base = q.path.rsplit('/').next().unwrap_or("file");
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{base}\"")) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(resp)
}

#[derive(Deserialize, Default)]
pub struct CommitsQuery {
    pub r#ref: Option<String>,
    pub path: Option<String>,
    pub q: Option<String>,
    pub author: Option<String>,
    pub limit: Option<usize>,
    pub skip: Option<usize>,
}

pub async fn commits(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<CommitsQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let out = gitx::log_json(
        &st.cfg.git_bin,
        &bare,
        rev,
        q.path.as_deref(),
        q.q.as_deref(),
        q.author.as_deref(),
        q.limit.unwrap_or(50),
        q.skip.unwrap_or(0),
    )
    .await?;
    Ok(Json(out))
}

pub async fn commit_detail(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((name, sha)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let out = gitx::commit_json(&st.cfg.git_bin, &bare, &sha).await?;
    Ok(Json(out))
}

pub async fn branches(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let out = gitx::refs_json(&st.cfg.git_bin, &bare).await?;
    Ok(Json(out))
}

pub async fn gc_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = match load_meta(&st, &name).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {name}"))),
    };
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let before = st.sync.local_size(&bare).await;
    gitx::gc_bare(&st.cfg.git_bin, &bare).await?;
    st.sync.sync_out(&name).await?;
    let after = st.sync.local_size(&bare).await;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({
        "repo": name,
        "bytes_before": before,
        "bytes_after": after,
    })))
}

// ------------------------------------------------------------------ import

#[derive(Deserialize)]
pub struct ImportReq {
    pub url: String,
    pub name: Option<String>,
    pub visibility: Option<String>,
    pub description: Option<String>,
}

fn host_is_private(host: &str) -> bool {
    let h = host.trim_matches(|c| c == '[' || c == ']');
    let lower = h.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".local") || lower.ends_with(".lan") {
        return true;
    }
    let v4: Option<Vec<u32>> = lower.split('.').collect::<Vec<_>>().iter().map(|s| s.parse::<u32>().ok()).collect();
    if let Some(o) = v4 {
        if o.len() == 4 {
            return o[0] == 10
                || o[0] == 127
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                || o[0] == 0;
        }
    }
    lower == "::1" || lower == "::"
}

fn validate_import_url(url: &str, allow_private: bool) -> ApiResult<()> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| ApiError::bad_request("INVALID_URL", "import URL must be http(s)"))?;
    if rest.contains('@') {
        return Err(ApiError::bad_request(
            "INVALID_URL",
            "import URL must not contain credentials",
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal [::1]:8080
        match stripped.find(']') {
            Some(end) => &stripped[..end],
            None => return Err(ApiError::bad_path("invalid URL authority")),
        }
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(ApiError::bad_path("import URL has no host"));
    }
    if !allow_private && host_is_private(host) {
        return Err(ApiError::bad_request(
            "PRIVATE_HOST",
            "import from private/loopback hosts is disabled (set OGIT_IMPORT_ALLOW_PRIVATE=1 to allow)",
        ));
    }
    Ok(())
}

fn derive_repo_name(url: &str) -> Option<String> {
    let tail = url.trim_end_matches('/').rsplit('/').next()?;
    let tail = tail.strip_suffix(".git").unwrap_or(tail);
    let tail = tail.split('?').next().unwrap_or(tail);
    if gitx::valid_repo_name(tail) {
        Some(tail.to_string())
    } else {
        None
    }
}

pub async fn import_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ImportReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_auth(&st, &headers).await?;
    validate_import_url(&req.url, st.cfg.import_allow_private)?;
    let name = match &req.name {
        Some(n) if !n.trim().is_empty() => clean_name(n)?,
        _ => derive_repo_name(&req.url).ok_or_else(|| {
            ApiError::bad_request("INVALID_NAME", "could not derive a repository name from the URL; pass name explicitly")
        })?,
    };
    let visibility = check_visibility(req.visibility.as_deref().unwrap_or("private"))?;
    let _guard = lock_repo(&st.locks, &name).await;
    if load_meta(&st, &name).await?.is_some() {
        return Err(ApiError::conflict(
            "REPO_EXISTS",
            format!("repository {name} already exists"),
        ));
    }
    let bare = st.sync.bare_dir(&name);
    if bare.exists() {
        let _ = tokio::fs::remove_dir_all(&bare).await;
    }
    gitx::import_clone(&st.cfg.git_bin, &req.url, &bare).await?;
    gitx::ensure_head(&st.cfg.git_bin, &bare).await?;
    gitx::ensure_receive_config(
        &st.cfg.git_bin,
        &bare,
        st.cfg.accept_shallow_push,
        st.cfg.deny_non_fast_forward,
    )
    .await?;
    let refs = gitx::refs_json(&st.cfg.git_bin, &bare).await?;
    let default_branch = refs["default_branch"].as_str().unwrap_or("main").to_string();
    st.sync.sync_out(&name).await?;
    let meta = RepoMeta::new(
        &name,
        req.description.clone().unwrap_or_default(),
        visibility,
        default_branch,
    );
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok((StatusCode::CREATED, Json(meta_json(&st, &meta, refs))))
}

// ------------------------------------------------------------------ upload

async fn incoming_temp(st: &AppState, basename: &str, data: &[u8]) -> ApiResult<PathBuf> {
    let dir = st.cfg.cache_root.join(".work").join(gitx::rand_suffix());
    tokio::fs::create_dir_all(&dir).await?;
    let p = dir.join(basename);
    tokio::fs::write(&p, data).await?;
    Ok(p)
}

pub async fn upload_commit(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    mut mp: Multipart,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = match load_meta(&st, &name).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {name}"))),
    };
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let refs = gitx::refs_json(&st.cfg.git_bin, &bare).await?;
    let default_branch = refs["default_branch"]
        .as_str()
        .unwrap_or("main")
        .to_string();

    let incoming_dir = st
        .cfg
        .cache_root
        .join(".work")
        .join(format!("{}-incoming", gitx::rand_suffix()));
    tokio::fs::create_dir_all(&incoming_dir).await?;

    let mut branch = String::new();
    let mut target_path = String::new();
    let mut message = String::new();
    let mut author_name = String::new();
    let mut author_email = String::new();
    let mut removals: Vec<String> = Vec::new();
    let mut incoming: Vec<(PathBuf, String)> = Vec::new();
    let mut idx = 0usize;

    let collect_result: ApiResult<()> = async {
        while let Some(field) = mp.next_field().await.map_err(|e| {
            ApiError::bad_request("BAD_MULTIPART", e.body_text())
        })? {
            let fname = field.name().unwrap_or("").to_string();
            if let Some(original) = field.file_name().map(|s| s.to_string()) {
                let base = gitx::valid_upload_basename(&original).ok_or_else(|| {
                    ApiError::bad_request("INVALID_FILENAME", format!("invalid file name: {original}"))
                })?;
                let dest = incoming_dir.join(format!("{idx}-{base}"));
                idx += 1;
                let mut file = tokio::fs::File::create(&dest).await?;
                let mut field = field;
                while let Some(chunk) = field.chunk().await.map_err(|e| {
                    ApiError::bad_request("BAD_MULTIPART", e.body_text())
                })? {
                    file.write_all(&chunk).await?;
                }
                file.flush().await?;
                incoming.push((dest, base));
            } else {
                let text = field.text().await.map_err(|e| {
                    ApiError::bad_request("BAD_MULTIPART", e.body_text())
                })?;
                match fname.as_str() {
                    "branch" => branch = text.trim().to_string(),
                    "path" => target_path = text,
                    "message" => message = text,
                    "author_name" => author_name = text.trim().to_string(),
                    "author_email" => author_email = text.trim().to_string(),
                    "remove" => {
                        for line in text.lines() {
                            let line = line.trim();
                            if !line.is_empty() {
                                removals.push(line.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = collect_result {
        let _ = tokio::fs::remove_dir_all(&incoming_dir).await;
        return Err(e);
    }
    if incoming.is_empty() && removals.is_empty() {
        let _ = tokio::fs::remove_dir_all(&incoming_dir).await;
        return Err(ApiError::bad_request("NO_FILES", "no files uploaded and no removals specified"));
    }
    if message.trim().is_empty() {
        message = format!(
            "Upload {} file(s) via ogit web UI",
            incoming.len()
        );
    }
    let effective_branch = if branch.is_empty() {
        default_branch.clone()
    } else {
        branch.clone()
    };
    let sha = gitx::commit_files(
        &st.cfg.git_bin,
        &st.cfg.cache_root,
        &bare,
        &default_branch,
        &gitx::CommitFilesOpts {
            branch: effective_branch.clone(),
            target_path,
            message,
            author_name: if author_name.is_empty() {
                st.cfg.upload_author_name.clone()
            } else {
                author_name
            },
            author_email: if author_email.is_empty() {
                st.cfg.upload_author_email.clone()
            } else {
                author_email
            },
            removals: removals.clone(),
            incoming: incoming.clone(),
        },
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&incoming_dir).await;
    let sha = sha?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({
        "repo": name,
        "branch": effective_branch,
        "commit": sha,
        "uploaded": incoming.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(),
        "removed": removals,
    })))
}

// ------------------------------------------------------- smart HTTP / SPA

fn text_response(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))],
        msg.to_string(),
    )
        .into_response()
}

pub async fn fallback(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    body: Body,
) -> Response {
    let full_path = uri.path().to_string();
    // axum nest() already strips the mount prefix from Uri, while
    // OriginalUri-style paths retain it — accept only a strip whose
    // remainder is empty or slash-led. Blindly stripping would eat a
    // repo named like the mount itself (base /ogit, repo "ogit" ->
    // nest-stripped "/ogit.git/..." -> ".git/..." -> bogus 404).
    let path = if st.cfg.base_path.is_empty() {
        full_path.clone()
    } else {
        match full_path.strip_prefix(&st.cfg.base_path) {
            Some("") => "/".to_string(),
            Some(s) if s.starts_with('/') => s.to_string(),
            _ => full_path.clone(),
        }
    };
    let trimmed = path.trim_start_matches('/');
    let mut segs = trimmed.split('/').filter(|s| !s.is_empty());
    let first = match segs.next() {
        Some(f) => f.to_string(),
        None => return ui::handler(headers).await,
    };
    let first_decoded = urlencoding::decode(&first)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| first.clone());
    let Some(name_with_git) = first_decoded.strip_suffix(".git") else {
        return ui::handler(headers).await;
    };
    let name = name_with_git.to_string();
    if !gitx::valid_repo_name(&name) {
        return text_response(StatusCode::NOT_FOUND, "repository not found\n");
    }
    // Validate every remaining segment after percent-decoding: no traversal,
    // separators, or control chars may reach git http-backend's PATH_INFO.
    let mut decoded_segs: Vec<String> = Vec::new();
    for seg in segs {
        let decoded = urlencoding::decode(seg)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| seg.to_string());
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.chars().any(|c| c.is_control())
        {
            return text_response(StatusCode::BAD_REQUEST, "bad path\n");
        }
        decoded_segs.push(decoded);
    }
    let rest = if decoded_segs.is_empty() {
        String::new()
    } else {
        format!("/{}", decoded_segs.join("/"))
    };
    let query_raw = uri.query().unwrap_or("").to_string();
    let is_receive = rest.contains("git-receive-pack")
        || query_raw.contains("service=git-receive-pack");
    let authed = authed(&st, &headers).await;

    // Existence + visibility (meta first, bare listing fallback).
    let meta = match st.store.get_meta(&st.cfg.ostore_prefix, &name).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e.message, "ostore meta lookup failed");
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "storage unavailable\n");
        }
    };
    let exists = match &meta {
        Some(_) => true,
        None => match st.sync.repo_exists_remote(&name).await {
            Ok(v) => v,
            Err(_) => false,
        },
    };
    if !exists {
        return text_response(StatusCode::NOT_FOUND, "repository not found\n");
    }
    let public = meta.as_ref().map(|m| m.is_public()).unwrap_or(false);
    if is_receive && !authed {
        return basic_challenge();
    }
    if !public && !authed {
        return basic_challenge();
    }

    // --- Git LFS -------------------------------------------------------
    // LFS is answered entirely from ostore: it must never materialize the
    // bare repo (a clone should not have to download LFS content) and must
    // run before the repo lock, since `git lfs push` hits it before refs.
    if decoded_segs.first().map(|s| s.as_str()) == Some("info")
        && decoded_segs.get(1).map(|s| s.as_str()) == Some("lfs")
    {
        let lfs_segs: Vec<String> = decoded_segs[2..].to_vec();
        return lfs::dispatch(&st, &name, &lfs_segs, &method, &headers, body).await;
    }

    let body = match decode_request_body(&headers, body) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(repo = %name, path = %rest, error = %e.message, "unsupported request encoding");
            return e.into_response();
        }
    };
    let req_started = Instant::now();
    let t_sync_in = Instant::now();
    let _guard = lock_repo(&st.locks, &name).await;
    if let Err(e) = st.sync.sync_in(&name).await {
        tracing::error!(error = %e.message, repo = %name, "sync_in failed");
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "storage sync failed\n");
    }
    let ms_sync_in = t_sync_in.elapsed().as_millis() as u64;
    let bare = st.sync.bare_dir(&name);
    let git_protocol = headers
        .get("git-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let client = metrics::client_from_ua(
        headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok()),
    );
    // Pushes (receive-pack) keep the buffered path: the response is small,
    // and sync-back-to-ostore must finish before we answer (durability).
    // Everything else streams: CGI headers go out immediately and the body
    // flows straight through, so large clones never wait for whole-pack
    // generation behind a proxy/tunnel timeout.
    if is_receive {
        st.metrics.git_receives.fetch_add(1, Ordering::Relaxed);
        // Apply the receive policy to repos that predate it.
        if let Err(e) = gitx::ensure_receive_config(
            &st.cfg.git_bin,
            &bare,
            st.cfg.accept_shallow_push,
            st.cfg.deny_non_fast_forward,
        )
        .await
        {
            tracing::warn!(error = %e.message, repo = %name, "receive config not applied");
        }
        let content_length = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        // The request head is the only place where a client declares its
        // shallow boundaries: capture it before receive-pack consumes it.
        let (head, probed_body, counter) = probe_body(body, 64 * 1024).await;
        let shallow_lines = metrics::count_shallow_lines(&head);
        let t_backend = Instant::now();
        let cgi = match gitx::http_backend(
            &st.cfg.git_bin,
            &st.cfg.cache_root,
            &name,
            &rest,
            method.as_str(),
            &query_raw,
            content_type.as_deref(),
            git_protocol.clone(),
            if authed { Some("ogit") } else { None },
            probed_body,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e.message, repo = %name, "http-backend failed");
                return text_response(StatusCode::INTERNAL_SERVER_ERROR, "git backend failed\n");
            }
        };
        let ms_backend = t_backend.elapsed().as_millis() as u64;
        let bytes_in = counter.load(Ordering::Relaxed);
        let report = read_push_report(&cgi.file, cgi.offset).await;
        let (unpack_ok, refs) = metrics::parse_push_report(&report);

        // Push durability + maintenance. Full gc (which repacks every
        // object into a new pack that would then re-upload whole) is only
        // worthwhile for small repos; large repos get the cheap
        // prune-packed, and the pushed pack syncs incrementally.
        let mut ms_gc = 0u64;
        let mut ms_sync_out = 0u64;
        let mut gc_skipped = false;
        if method == Method::POST {
            let size = st.sync.local_size(&bare).await;
            let t_gc = Instant::now();
            if size <= st.cfg.auto_gc_max_bytes {
                if let Err(e) = gitx::gc_bare(&st.cfg.git_bin, &bare).await {
                    tracing::warn!(error = %e.message, repo = %name, "post-push gc failed (continuing)");
                }
            } else {
                gc_skipped = true;
                tracing::info!(
                    repo = %name,
                    bytes = size,
                    threshold = st.cfg.auto_gc_max_bytes,
                    "skipping post-push gc for large repo; prune-packed only (run gc manually via UI/API)"
                );
                gitx::prune_packed(&st.cfg.git_bin, &bare).await;
            }
            ms_gc = t_gc.elapsed().as_millis() as u64;
            let t_out = Instant::now();
            if let Err(e) = st.sync.sync_out(&name).await {
                tracing::error!(error = %e.message, repo = %name, "post-push sync_out failed");
                return text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "push received locally but failed to persist to storage; retry the push\n",
                );
            }
            ms_sync_out = t_out.elapsed().as_millis() as u64;
            if let Some(mut m) = meta.clone() {
                m.touch();
                if let Err(e) = st.store.put_meta(&st.cfg.ostore_prefix, &m).await {
                    tracing::warn!(error = %e.message, repo = %name, "meta touch failed after push");
                }
            }
        }
        let rejected = refs.iter().filter(|r| !r.ok).count() as u64;
        let updated = refs.len() as u64 - rejected;
        let repo_bytes = st.sync.local_size(&bare).await;
        let ev = metrics::PushEvent {
            ts: chrono::Utc::now().to_rfc3339(),
            repo: name.clone(),
            client,
            protocol: git_protocol.unwrap_or_else(|| "v0".to_string()),
            content_length,
            bytes_in,
            shallow_lines,
            unpack_ok,
            refs,
            updated,
            rejected,
            status: cgi.status,
            ms_total: req_started.elapsed().as_millis() as u64,
            ms_sync_in,
            ms_backend,
            ms_gc,
            ms_sync_out,
            gc_skipped,
            repo_bytes,
        };
        if shallow_lines > 0 {
            tracing::warn!(
                repo = %name,
                shallow_lines,
                accept = st.cfg.accept_shallow_push,
                "push from a SHALLOW client: the mirror's history is cut at these boundaries"
            );
        }
        tracing::info!(
            repo = %name,
            bytes_in,
            updated,
            rejected,
            shallow_lines,
            ms = ev.ms_total,
            "push"
        );
        st.metrics.bytes_in.fetch_add(bytes_in, Ordering::Relaxed);
        st.metrics.record_push(ev);

        let status = StatusCode::from_u16(cgi.status).unwrap_or(StatusCode::OK);
        let mut builder = Response::builder().status(status);
        for (k, v) in &cgi.headers {
            let lk = k.to_ascii_lowercase();
            if lk == "status" || lk == "content-length" {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                axum::http::HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                builder = builder.header(hn, hv);
            }
        }
        let file_meta = tokio::fs::metadata(&cgi.file).await.ok();
        let total = file_meta.map(|m| m.len()).unwrap_or(0);
        let body_len = total.saturating_sub(cgi.offset);
        builder = builder.header(header::CONTENT_LENGTH, body_len);
        let mut file = match tokio::fs::File::open(&cgi.file).await {
            Ok(f) => f,
            Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "backend output missing\n"),
        };
        {
            use tokio::io::AsyncSeekExt;
            let _ = file.seek(std::io::SeekFrom::Start(cgi.offset)).await;
        }
        return builder
            .body(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
            .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "bad response\n"));
    }

    // Read-only (upload-pack / dumb HTTP): stream the CGI output through.
    st.metrics.git_uploads.fetch_add(1, Ordering::Relaxed);
    // OGIT_DEBUG_BODIES=1 records the first 128 bytes of a read request so a
    // failing transport can be diagnosed without guessing (a garbled
    // "bad line length character" in upload-pack is otherwise unattributable).
    let mut body = body;
    if std::env::var("OGIT_DEBUG_BODIES").as_deref() == Ok("1") && method == Method::POST {
        let (head, probed, _counter) = probe_body(body, 4096).await;
        body = probed;
        let show = &head[..head.len().min(128)];
        tracing::warn!(
            repo = %name,
            path = %rest,
            content_length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).unwrap_or("-"),
            content_encoding = headers.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("-"),
            transfer_encoding = headers.get(header::TRANSFER_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("-"),
            expect = headers.get("expect").and_then(|v| v.to_str().ok()).unwrap_or("-"),
            head_hex = %hex::encode(show),
            head_ascii = %String::from_utf8_lossy(show),
            "read request body head"
        );
    }
    let t_backend = Instant::now();
    match gitx::http_backend_stream(
        &st.cfg.git_bin,
        &st.cfg.cache_root,
        &name,
        &rest,
        method.as_str(),
        &query_raw,
        content_type.as_deref(),
        git_protocol.clone(),
        if authed { Some("ogit") } else { None },
        body,
    )
    .await
    {
        Ok((status_code, hdrs, stream_body)) => {
            st.metrics.record_fetch(metrics::FetchEvent {
                ts: chrono::Utc::now().to_rfc3339(),
                repo: name.clone(),
                client,
                protocol: git_protocol.unwrap_or_else(|| "v0".to_string()),
                service: if rest.contains("upload-pack") {
                    "git-upload-pack".to_string()
                } else {
                    "http".to_string()
                },
                status: status_code,
                ms_total: req_started.elapsed().as_millis() as u64,
                ms_sync_in,
                ms_backend: t_backend.elapsed().as_millis() as u64,
            });
            let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(status);
            for (k, v) in &hdrs {
                let lk = k.to_ascii_lowercase();
                if lk == "status" || lk == "content-length" {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    axum::http::HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            builder
                .body(stream_body)
                .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "bad response\n"))
        }
        Err(e) => {
            tracing::error!(error = %e.message, repo = %name, "http-backend (stream) failed");
            text_response(StatusCode::INTERNAL_SERVER_ERROR, "git backend failed\n")
        }
    }
}

/// Which request encodings arrive on git smart-HTTP bodies. git's remote-curl
/// gzips a request body when it is small (a v0 "want" list of 18 refs is 584
/// bytes gzipped) and announces it with `Content-Encoding: gzip`. Passing those
/// bytes through untouched makes `git upload-pack` fail with
/// "protocol error: bad line length character", so decode before the CGI.
#[derive(Debug, PartialEq, Eq)]
pub enum ReqEncoding {
    Identity,
    Gzip,
}

pub fn request_encoding(headers: &HeaderMap) -> Result<ReqEncoding, String> {
    let raw = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "" | "identity" => Ok(ReqEncoding::Identity),
        "gzip" | "x-gzip" => Ok(ReqEncoding::Gzip),
        other => Err(other.to_string()),
    }
}

/// Wrap a request body in a streaming gzip decoder when needed.
fn decode_request_body(headers: &HeaderMap, body: Body) -> Result<Body, ApiError> {
    match request_encoding(headers) {
        Ok(ReqEncoding::Identity) => Ok(body),
        Ok(ReqEncoding::Gzip) => {
            let reader = tokio_util::io::StreamReader::new(
                body.into_data_stream()
                    .map(|r| r.map_err(|e| std::io::Error::other(e.to_string()))),
            );
            let decoder = async_compression::tokio::bufread::GzipDecoder::new(
                tokio::io::BufReader::new(reader),
            );
            Ok(Body::from_stream(tokio_util::io::ReaderStream::new(decoder)))
        }
        Err(other) => Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "UNSUPPORTED_CONTENT_ENCODING",
            format!("unsupported request Content-Encoding: {other}"),
        )),
    }
}

/// Split the first `limit` bytes off a request body so the push head can be
/// inspected, then replay them as a stream. Bytes are counted as they flow,
/// so `counter` is the true number of body bytes the server accepted.
async fn probe_body(body: Body, limit: usize) -> (Vec<u8>, Body, Arc<AtomicU64>) {
    let counter = Arc::new(AtomicU64::new(0));
    let mut stream = body.into_data_stream();
    let mut head: Vec<u8> = Vec::new();
    while head.len() < limit {
        match stream.next().await {
            Some(Ok(chunk)) => head.extend_from_slice(&chunk),
            Some(Err(_)) => break,
            None => break,
        }
    }
    let head_bytes = Bytes::from(head.clone());
    let c = counter.clone();
    let replay = futures::stream::once(async move { Ok::<Bytes, std::io::Error>(head_bytes) });
    let rest = stream.map(|r| r.map_err(|e| std::io::Error::other(e.to_string())));
    let counted = replay.chain(rest).map(move |r| {
        if let Ok(ref b) = r {
            c.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
        r
    });
    (head, Body::from_stream(counted), counter)
}

/// Read the (small) receive-pack report that follows the CGI headers.
async fn read_push_report(path: &std::path::Path, offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    // Reports are a few hundred bytes; 256 KiB is a generous ceiling.
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match f.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 256 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

// ------------------------------------------------------------- metrics API

pub async fn metrics_prometheus(State(st): State<AppState>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        st.metrics.prometheus(),
    )
        .into_response()
}

pub async fn metrics_json(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !authed(&st, &headers).await {
        st.metrics.auth_denied.fetch_add(1, Ordering::Relaxed);
        return text_response(StatusCode::UNAUTHORIZED, "authentication required\n");
    }
    axum::Json(metrics::summary_json(&st.metrics, 50)).into_response()
}

#[derive(Deserialize)]
pub struct LimitQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn metrics_pushes(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Response {
    if !authed(&st, &headers).await {
        st.metrics.auth_denied.fetch_add(1, Ordering::Relaxed);
        return text_response(StatusCode::UNAUTHORIZED, "authentication required\n");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 512);
    axum::Json(json!({
        "pushes": st.metrics.recent_pushes(limit),
        "fetches": st.metrics.recent_fetches(limit),
    }))
    .into_response()
}

/// `GET /api/repos/{name}/health` — the read-only view we were missing while
/// debugging: is the mirror shallow (cut history), how many refs/objects, how
/// big, how many LFS objects, and what did the last push actually do.
pub async fn repo_health(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let mut meta = match load_meta(&st, &name).await? {
        Some(m) => m,
        None => return Err(ApiError::not_found(&format!("repository {name}"))),
    };
    let prefix = st.sync.bare_prefix(&name);
    let files = st.store.list_files(&prefix).await?;
    let strip = format!("{prefix}/");
    let mut bytes: u64 = 0;
    let mut loose: u64 = 0;
    let mut packs: u64 = 0;
    let mut refs: BTreeMap<String, String> = BTreeMap::new();
    let mut remote_shallow = false;
    for (path, (size, _sha)) in &files {
        bytes += *size;
        let rel = path.strip_prefix(&strip).unwrap_or(path);
        if rel.starts_with("objects/pack/") && rel.ends_with(".pack") {
            packs += 1;
        } else if rel.starts_with("objects/") && rel.len() >= "objects/ab/".len() {
            loose += 1;
        }
        if rel == "shallow" {
            remote_shallow = true;
        }
        if let Some(r) = rel.strip_prefix("refs/heads/") {
            refs.insert(r.to_string(), "refs/heads".to_string());
        } else if let Some(r) = rel.strip_prefix("refs/tags/") {
            refs.insert(r.to_string(), "refs/tags".to_string());
        }
    }
    // Packed refs live in one file; count them without downloading it.
    let packed_ref_count = if files.contains_key(&format!("{strip}packed-refs")) {
        let _guard = lock_repo(&st.locks, &name).await;
        if st.sync.sync_in(&name).await.is_ok() {
            match tokio::fs::read_to_string(st.sync.bare_dir(&name).join("packed-refs")).await {
                Ok(text) => text
                    .lines()
                    .filter(|l| !l.starts_with('#') && !l.starts_with('^') && !l.trim().is_empty())
                    .count() as u64,
                Err(_) => 0,
            }
        } else {
            0
        }
    } else {
        0
    };
    let (lfs_objects, lfs_bytes) = lfs::stats(&st, &name).await.unwrap_or((0, 0));
    let last_push = st
        .metrics
        .recent_pushes(512)
        .into_iter()
        .filter(|e| e.repo == name)
        .next_back();
    meta.touch();
    let _ = st.store.put_meta(&st.cfg.ostore_prefix, &meta).await;
    Ok(Json(json!({
        "repo": name,
        "visibility": meta.visibility,
        "default_branch": meta.default_branch,
        "updated_at": meta.updated_at,
        "bytes": bytes,
        "objects_loose": loose,
        "packs": packs,
        "refs_stored": refs.len() as u64 + packed_ref_count,
        "shallow": remote_shallow,
        "shallow_note": if remote_shallow {
            "history is cut (a client pushed from a shallow clone); the missing commits do not exist on the server"
        } else {
            "full history"
        },
        "accept_shallow_push": st.cfg.accept_shallow_push,
        "lfs": { "objects": lfs_objects, "bytes": lfs_bytes },
        "last_push": last_push,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_encoding_detection() {
        let mut h = HeaderMap::new();
        assert_eq!(request_encoding(&h), Ok(ReqEncoding::Identity));
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert_eq!(request_encoding(&h), Ok(ReqEncoding::Gzip));
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("GZIP"));
        assert_eq!(request_encoding(&h), Ok(ReqEncoding::Gzip));
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
        assert_eq!(request_encoding(&h), Err("br".to_string()));
    }

    #[test]
    fn private_host_detection() {
        assert!(host_is_private("127.0.0.1"));
        assert!(host_is_private("10.0.0.5"));
        assert!(host_is_private("172.20.1.1"));
        assert!(host_is_private("192.168.1.1"));
        assert!(host_is_private("localhost"));
        assert!(!host_is_private("8.8.8.8"));
        assert!(!host_is_private("github.com"));
        assert!(!host_is_private("172.32.0.1"));
    }

    #[test]
    fn import_url_rules() {
        assert!(validate_import_url("https://github.com/a/b.git", false).is_ok());
        assert!(validate_import_url("http://127.0.0.1:19083/git/demo.git", false).is_err());
        assert!(validate_import_url("http://127.0.0.1:19083/git/demo.git", true).is_ok());
        assert!(validate_import_url("https://user:pw@github.com/a/b.git", false).is_err());
        assert!(validate_import_url("git://github.com/a/b.git", false).is_err());
        assert_eq!(
            derive_repo_name("https://github.com/example/project.git"),
            Some("project".to_string())
        );
    }
}


// -------------------------------------------------- v0.2 read & intel routes

#[derive(Deserialize)]
pub struct RefPathQuery {
    pub r#ref: Option<String>,
    pub path: Option<String>,
}

#[derive(Deserialize)]
pub struct RefOnlyQuery {
    pub r#ref: Option<String>,
}

#[derive(Deserialize)]
pub struct CompareQuery {
    pub base: String,
    pub head: String,
}

#[derive(Deserialize)]
pub struct ResolveQuery {
    pub rev: String,
}

#[derive(Deserialize)]
pub struct ArchiveQuery {
    pub r#ref: Option<String>,
    pub format: Option<String>,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub r#ref: Option<String>,
    pub q: String,
    pub regex: Option<String>,
    pub case: Option<String>,
    pub path: Option<String>,
}

#[derive(Deserialize)]
pub struct SymbolsQuery {
    pub r#ref: Option<String>,
    pub q: Option<String>,
    pub kind: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct DefinitionQuery {
    pub r#ref: Option<String>,
    pub name: String,
    pub path: Option<String>,
}

#[derive(Deserialize)]
pub struct ReferencesQuery {
    pub r#ref: Option<String>,
    pub name: String,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct GraphQuery {
    pub r#ref: Option<String>,
    pub prefix: Option<String>,
}

fn truthy_flag(v: Option<&str>) -> bool {
    matches!(v, Some("1" | "true" | "yes" | "on"))
}

pub async fn blame(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefPathQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let path = q.path.as_deref().unwrap_or("");
    Ok(Json(gitx::blame_json(&st.cfg.git_bin, &bare, rev, path).await?))
}

pub async fn compare(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<CompareQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    Ok(Json(gitx::compare_json(&st.cfg.git_bin, &bare, &q.base, &q.head).await?))
}

pub async fn resolve_rev(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ResolveQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    Ok(Json(gitx::resolve_rev_json(&st.cfg.git_bin, &bare, &q.rev).await?))
}

pub async fn files_list(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefOnlyQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    Ok(Json(gitx::files_json(&st.cfg.git_bin, &bare, rev).await?))
}

pub async fn archive(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ArchiveQuery>,
) -> ApiResult<Response> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let fmt = q.format.as_deref().unwrap_or("zip");
    let (filename, ctype, body) =
        gitx::archive_stream(&st.cfg.git_bin, &bare, &name, rev, fmt).await?;
    let disp = format!("attachment; filename=\"{filename}\"");
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(ctype)),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&disp).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response())
}

pub async fn search_code(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<SearchQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let regex = truthy_flag(q.regex.as_deref());
    let case_sensitive = truthy_flag(q.case.as_deref());
    // Token queries use the persistent inverted index (BM25-ranked);
    // regex / case-sensitive queries keep the exact git-grep path. Any
    // index failure falls back to git grep rather than failing search.
    if !regex && !case_sensitive && !q.q.trim().is_empty() {
        // pidx (vendored C inverted index, BM25 + block-max pruning);
        // any failure falls back to the exact git-grep path below.
        if let Ok(v) = pidx::search_json(
            &st.cfg.git_bin,
            &st.cfg.cache_root,
            &name,
            &bare,
            rev,
            q.q.trim(),
            q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        )
        .await
        {
            return Ok(Json(v));
        }
    }
    Ok(Json(
        gitx::search_json(
            &st.cfg.git_bin,
            &bare,
            rev,
            &q.q,
            regex,
            case_sensitive,
            q.path.as_deref(),
        )
        .await?,
    ))
}

pub async fn stats(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefOnlyQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    Ok(Json(intel::stats_json(&st.cfg.git_bin, &bare, &idx).await?))
}

pub async fn symbols(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<SymbolsQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    Ok(Json(intel::symbols_json(
        &idx,
        q.q.as_deref().unwrap_or(""),
        q.kind.as_deref().unwrap_or(""),
        q.limit.unwrap_or(50),
    )))
}

pub async fn outline(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefPathQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    Ok(Json(intel::outline_json(&idx, q.path.as_deref().unwrap_or(""))?))
}

pub async fn definition(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<DefinitionQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    Ok(Json(intel::definition_json(
        &idx,
        &q.name,
        q.path.as_deref().unwrap_or(""),
    )))
}

pub async fn references(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ReferencesQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    Ok(Json(
        intel::references_json(&st.cfg.git_bin, &bare, &idx, &q.name, q.limit.unwrap_or(200)).await?,
    ))
}


/// Build (or reuse) the pgraph CSR snapshot for this commit and load
/// adjacency in the canonical docid space. Edges come from the intel
/// indexer's resolved imports; topology queries are then served by
/// the C graph reader (see pidx docs/graph.md for the split).
async fn load_graph_adjacency(
    st: &AppState,
    name: &str,
    bare: &std::path::Path,
    idx: &intel::RepoIndex,
) -> ApiResult<(Vec<pidx::DocFile>, Vec<Vec<u32>>, Vec<Vec<u32>>)> {
    let docs = pidx::doc_list(&st.cfg.git_bin, bare, &idx.commit).await?;
    let edges: Vec<(String, String)> = idx
        .files
        .iter()
        .flat_map(|f| {
            f.imports
                .iter()
                .filter_map(|e| e.target.as_ref().map(|t| (f.path.clone(), t.clone())))
        })
        .collect();
    let gpath = pidx::ensure_graph(&st.cfg.cache_root, name, &idx.commit, &docs, &edges).await?;
    let (out_adj, in_adj) = pidx::load_adjacency(&gpath)?;
    Ok((docs, out_adj, in_adj))
}

fn graph_json_pgr(
    idx: &intel::RepoIndex,
    docs: &[pidx::DocFile],
    out_adj: &[Vec<u32>],
    prefix: &str,
) -> Value {
    let prefix = prefix.trim().trim_matches('/');
    let in_scope = |p: &str| {
        prefix.is_empty() || p == prefix || p.starts_with(&format!("{prefix}/"))
    };
    let known: std::collections::HashSet<&str> =
        idx.files.iter().map(|f| f.path.as_str()).collect();
    let mut degree: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut edges_raw: Vec<(&str, &str)> = Vec::new();
    for (src_id, dsts) in out_adj.iter().enumerate() {
        let Some(src) = docs.get(src_id).map(|d| d.path.as_str()) else { continue };
        if !in_scope(src) || !known.contains(src) {
            continue;
        }
        for &dst_id in dsts {
            let Some(dst) = docs.get(dst_id as usize).map(|d| d.path.as_str()) else { continue };
            if dst != src && in_scope(dst) && known.contains(dst) {
                edges_raw.push((src, dst));
                *degree.entry(src).or_insert(0) += 1;
                *degree.entry(dst).or_insert(0) += 1;
            }
        }
    }
    let mut candidates: Vec<&intel::FileEntry> = idx
        .files
        .iter()
        .filter(|f| in_scope(&f.path))
        .collect();
    candidates.sort_by(|a, b| {
        let da = degree.get(a.path.as_str()).copied().unwrap_or(0);
        let db = degree.get(b.path.as_str()).copied().unwrap_or(0);
        db.cmp(&da)
            .then_with(|| b.symbol_count.cmp(&a.symbol_count))
            .then_with(|| a.path.cmp(&b.path))
    });
    const MAX_NODES: usize = 400;
    let truncated = candidates.len() > MAX_NODES;
    let kept: std::collections::HashSet<&str> = candidates
        .iter()
        .take(MAX_NODES)
        .map(|f| f.path.as_str())
        .collect();
    let nodes: Vec<Value> = candidates
        .iter()
        .take(MAX_NODES)
        .map(|f| json!({"id": f.path, "lang": f.lang, "lines": f.lines, "symbols": f.symbol_count}))
        .collect();
    let edges: Vec<Value> = edges_raw
        .into_iter()
        .filter(|(a, b)| kept.contains(a) && kept.contains(b))
        .map(|(a, b)| json!({"from": a, "to": b}))
        .collect();
    json!({"commit": idx.commit, "nodes": nodes, "edges": edges, "truncated": truncated})
}

pub async fn deps(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefPathQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    // Topology (imported_by) from pgraph when available; raw import
    // annotations (raw/line) still come from the intel index.
    if let Ok((docs, _out_adj, in_adj)) =
        load_graph_adjacency(&st, &name, &bare, &idx).await
    {
        let path = gitx::normalize_rel_path(q.path.as_deref().unwrap_or(""))?;
        if let Some(docid) = docs.iter().position(|d| d.path == path) {
            let imports: Vec<Value> = idx
                .files
                .iter()
                .find(|f| f.path == path)
                .map(|f| {
                    f.imports
                        .iter()
                        .map(|e| json!({"raw": e.raw, "line": e.line, "target": e.target}))
                        .collect()
                })
                .unwrap_or_default();
            let line_of = |p: &str| -> usize {
                idx.files
                    .iter()
                    .find(|f| f.path == p)
                    .and_then(|f| {
                        f.imports
                            .iter()
                            .find(|e| e.target.as_deref() == Some(path.as_str()))
                            .map(|e| e.line)
                    })
                    .unwrap_or(0)
            };
            let mut imported_by: Vec<Value> = in_adj[docid]
                .iter()
                .filter_map(|&src_id| docs.get(src_id as usize))
                .filter(|d| d.path != path)
                .map(|d| json!({"path": d.path, "line": line_of(&d.path)}))
                .collect();
            imported_by.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
            return Ok(Json(json!({
                "commit": idx.commit,
                "path": path,
                "imports": imports,
                "imported_by": imported_by,
                "engine": "pgraph-csr",
            })));
        }
    }
    Ok(Json(intel::deps_json(&idx, q.path.as_deref().unwrap_or(""))?))
}

pub async fn graph(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<GraphQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let idx = intel::get_or_build_index(&st.cfg.git_bin, &st.cfg.cache_root, &name, &bare, rev).await?;
    if let Ok((docs, out_adj, _in_adj)) = load_graph_adjacency(&st, &name, &bare, &idx).await {
        let mut v = graph_json_pgr(&idx, &docs, &out_adj, q.prefix.as_deref().unwrap_or(""));
        v["engine"] = json!("pgraph-csr");
        return Ok(Json(v));
    }
    Ok(Json(intel::graph_json(&idx, q.prefix.as_deref().unwrap_or(""))))
}

pub async fn related(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<RefPathQuery>,
) -> ApiResult<Json<Value>> {
    let name = clean_name(&name)?;
    readable_meta(&st, &name, &headers).await?;
    let _guard = lock_repo(&st.locks, &name).await;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let rev = q.r#ref.as_deref().unwrap_or("HEAD");
    let sha = gitx::resolve_commit(&st.cfg.git_bin, &bare, rev).await?;
    Ok(Json(
        intel::related_json(&st.cfg.git_bin, &bare, &sha, q.path.as_deref().unwrap_or("")).await?,
    ))
}

// -------------------------------------------------- v0.2 write routes

#[derive(Deserialize)]
pub struct CreateBranchReq {
    pub name: String,
    pub from: Option<String>,
}

pub async fn create_branch(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<CreateBranchReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let from = req
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.default_branch);
    let sha = gitx::create_branch(&st.cfg.git_bin, &bare, req.name.trim(), from).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok((StatusCode::CREATED, Json(json!({ "name": req.name.trim(), "sha": sha }))))
}

pub async fn delete_branch(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((name, branch)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    gitx::delete_branch(&st.cfg.git_bin, &bare, &branch, &meta.default_branch).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({ "deleted": branch })))
}

#[derive(Deserialize)]
pub struct CreateTagReq {
    pub name: String,
    pub target: Option<String>,
    pub message: Option<String>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
}

pub async fn create_tag(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<CreateTagReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let target = req
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.default_branch);
    let aname = req
        .author_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&st.cfg.upload_author_name);
    let aemail = req
        .author_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&st.cfg.upload_author_email);
    let sha = gitx::create_tag(
        &st.cfg.git_bin,
        &bare,
        req.name.trim(),
        target,
        req.message.as_deref(),
        aname,
        aemail,
    )
    .await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok((StatusCode::CREATED, Json(json!({ "name": req.name.trim(), "sha": sha }))))
}

pub async fn delete_tag(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((name, tag)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    gitx::delete_tag(&st.cfg.git_bin, &bare, &tag).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({ "deleted": tag })))
}

#[derive(Deserialize)]
pub struct PutContentReq {
    pub branch: Option<String>,
    pub path: String,
    pub content: String,
    pub message: String,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub base_oid: Option<String>,
    pub new_branch: Option<String>,
}

pub async fn put_contents(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<PutContentReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let branch = req
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.default_branch)
        .to_string();
    let opts = gitx::PutContentOpts {
        branch,
        path: req.path.clone(),
        content: req.content,
        message: req.message,
        author_name: req
            .author_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_name)
            .to_string(),
        author_email: req
            .author_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_email)
            .to_string(),
        base_oid: req.base_oid,
        new_branch: req
            .new_branch
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    };
    let (commit, out_branch, oid) =
        gitx::put_content(&st.cfg.git_bin, &st.cfg.cache_root, &bare, &opts).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({
        "commit": commit,
        "branch": out_branch,
        "path": gitx::normalize_rel_path(&req.path)?,
        "oid": oid,
    })))
}

#[derive(Deserialize)]
pub struct DeleteContentReq {
    pub branch: Option<String>,
    pub path: String,
    pub message: String,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
}

pub async fn delete_contents(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<DeleteContentReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let branch = req
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.default_branch)
        .to_string();
    let opts = gitx::DeleteContentOpts {
        branch: branch.clone(),
        path: req.path.clone(),
        message: req.message,
        author_name: req
            .author_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_name)
            .to_string(),
        author_email: req
            .author_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_email)
            .to_string(),
    };
    let commit =
        gitx::delete_content(&st.cfg.git_bin, &st.cfg.cache_root, &bare, &opts).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({
        "commit": commit,
        "branch": branch,
        "path": gitx::normalize_rel_path(&req.path)?,
    })))
}

#[derive(Deserialize)]
pub struct MergeReq {
    pub base: String,
    pub head: String,
    pub strategy: Option<String>,
    pub message: Option<String>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub delete_head: Option<bool>,
}

pub async fn merge_branch(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<MergeReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&st, &headers).await?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    let mut meta = load_meta(&st, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(&format!("repository {name}")))?;
    st.sync.sync_in(&name).await?;
    let bare = st.sync.bare_dir(&name);
    let opts = gitx::MergeOpts {
        base: req.base.trim().to_string(),
        head: req.head.trim().to_string(),
        strategy: req.strategy.unwrap_or_else(|| "merge".to_string()),
        message: req.message,
        author_name: req
            .author_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_name)
            .to_string(),
        author_email: req
            .author_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.cfg.upload_author_email)
            .to_string(),
        delete_head: req.delete_head.unwrap_or(false),
        default_branch: meta.default_branch.clone(),
    };
    let (commit, fast_forward) = gitx::merge_branches(&st.cfg.git_bin, &bare, &opts).await?;
    st.sync.sync_out(&name).await?;
    meta.touch();
    st.store.put_meta(&st.cfg.ostore_prefix, &meta).await?;
    Ok(Json(json!({
        "commit": commit,
        "base": opts.base,
        "fast_forward": fast_forward,
    })))
}
