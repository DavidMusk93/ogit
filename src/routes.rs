//! HTTP API + Git Smart HTTP dispatch + SPA fallback.

use std::path::PathBuf;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::gitx;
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

pub fn authed(headers: &HeaderMap, token: &str) -> bool {
    if let Some(v) = headers.get("x-ogit-token") {
        if let Ok(s) = v.to_str() {
            if ct_eq(s.as_bytes(), token.as_bytes()) {
                return true;
            }
        }
    }
    if let Some(v) = headers.get(header::AUTHORIZATION) {
        if let Ok(s) = v.to_str() {
            if let Some(t) = s.strip_prefix("Bearer ") {
                if ct_eq(t.trim().as_bytes(), token.as_bytes()) {
                    return true;
                }
            } else if let Some(b64) = s.strip_prefix("Basic ") {
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                    if let Ok(text) = String::from_utf8(decoded) {
                        // git accepts https://<token>@host, https://user:<token>@host.
                        if let Some((user, pass)) = text.split_once(':') {
                            if ct_eq(pass.as_bytes(), token.as_bytes())
                                || ct_eq(user.as_bytes(), token.as_bytes())
                            {
                                return true;
                            }
                        } else if ct_eq(text.as_bytes(), token.as_bytes()) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn require_auth(headers: &HeaderMap, token: &str) -> ApiResult<()> {
    if authed(headers, token) {
        Ok(())
    } else {
        Err(ApiError::unauthorized("a valid ogit token is required for this operation"))
    }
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
    let authed = authed(headers, &st.cfg.token);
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
    }))
}

pub async fn whoami(State(st): State<AppState>, headers: HeaderMap) -> Json<Value> {
    Json(json!({ "authed": authed(&headers, &st.cfg.token) }))
}

pub async fn help(State(st): State<AppState>) -> Json<Value> {
    let base = &st.cfg.base_path;
    Json(json!({
        "service": "ogit",
        "description": "Git hosting over ostore. Bare repositories live as ostore objects under <prefix>/<name>.git/; clone/push use Git Smart HTTP.",
        "clone_url_template": format!("https://<host>{base}/<repo>.git"),
        "auth": "Read: public repos are anonymous, private repos need the ogit token. Write: always token (Bearer, X-Ogit-Token, or HTTP Basic password).",
        "storage_layout": {
            "bare_repo": format!("{}/<name>.git/** (objects, refs, HEAD, packed-refs)", st.cfg.ostore_prefix),
            "meta": format!("{}/<name>.meta.json", st.cfg.ostore_prefix),
        },
        "endpoints": [
            "GET  /healthz",
            "GET  /api/whoami",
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
    let authed = authed(&headers, &st.cfg.token);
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
    require_auth(&headers, &st.cfg.token)?;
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
    Ok(Json(meta_json(&st, &meta, refs)))
}

#[derive(Deserialize)]
pub struct PatchReq {
    pub description: Option<String>,
    pub visibility: Option<String>,
}

pub async fn patch_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<PatchReq>,
) -> ApiResult<Json<Value>> {
    require_auth(&headers, &st.cfg.token)?;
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
    require_auth(&headers, &st.cfg.token)?;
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
    require_auth(&headers, &st.cfg.token)?;
    let name = clean_name(&name)?;
    let _guard = lock_repo(&st.locks, &name).await;
    if load_meta(&st, &name).await?.is_none() {
        return Err(ApiError::not_found(&format!("repository {name}")));
    }
    st.store
        .delete_dir_recursive(&st.sync.bare_prefix(&name))
        .await?;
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
    require_auth(&headers, &st.cfg.token)?;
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
    require_auth(&headers, &st.cfg.token)?;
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
    require_auth(&headers, &st.cfg.token)?;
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
    let path = if st.cfg.base_path.is_empty() {
        full_path.clone()
    } else {
        full_path
            .strip_prefix(&st.cfg.base_path)
            .map(|s| {
                if s.is_empty() {
                    "/".to_string()
                } else {
                    s.to_string()
                }
            })
            .unwrap_or_else(|| full_path.clone())
    };
    let trimmed = path.trim_start_matches('/');
    let mut segs = trimmed.split('/').filter(|s| !s.is_empty());
    let first = match segs.next() {
        Some(f) => f.to_string(),
        None => return ui::handler(headers).await,
    };
    let Some(name_with_git) = first.strip_suffix(".git") else {
        return ui::handler(headers).await;
    };
    let name = name_with_git.to_string();
    if !gitx::valid_repo_name(&name) {
        return text_response(StatusCode::NOT_FOUND, "repository not found\n");
    }
    let rest_segs: Vec<&str> = segs.collect();
    let rest = if rest_segs.is_empty() {
        String::new()
    } else {
        format!("/{}", rest_segs.join("/"))
    };
    let query_raw = uri.query().unwrap_or("").to_string();
    let is_receive = rest.contains("git-receive-pack")
        || query_raw.contains("service=git-receive-pack");
    let authed = authed(&headers, &st.cfg.token);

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

    let _guard = lock_repo(&st.locks, &name).await;
    if let Err(e) = st.sync.sync_in(&name).await {
        tracing::error!(error = %e.message, repo = %name, "sync_in failed");
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "storage sync failed\n");
    }
    let bare = st.sync.bare_dir(&name);
    let git_protocol = headers
        .get("git-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let cgi = match gitx::http_backend(
        &st.cfg.git_bin,
        &st.cfg.cache_root,
        &name,
        &rest,
        method.as_str(),
        &query_raw,
        content_type.as_deref(),
        git_protocol,
        if authed { Some("ogit") } else { None },
        body,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e.message, repo = %name, "http-backend failed");
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "git backend failed\n");
        }
    };

    // Push durability: gc + sync back to ostore BEFORE answering, so a
    // successful push response means the new refs are stored in ostore.
    if is_receive && method == Method::POST {
        if let Err(e) = gitx::gc_bare(&st.cfg.git_bin, &bare).await {
            tracing::warn!(error = %e.message, repo = %name, "post-push gc failed (continuing)");
        }
        if let Err(e) = st.sync.sync_out(&name).await {
            tracing::error!(error = %e.message, repo = %name, "post-push sync_out failed");
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "push received locally but failed to persist to storage; retry the push\n",
            );
        }
        if let Some(mut m) = meta.clone() {
            m.touch();
            if let Err(e) = st.store.put_meta(&st.cfg.ostore_prefix, &m).await {
                tracing::warn!(error = %e.message, repo = %name, "meta touch failed after push");
            }
        }
    }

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
    builder
        .body(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
        .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "bad response\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
