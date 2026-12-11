//! ostore HTTP client: the storage substrate. Bare repos are stored as
//! ordinary ostore objects under `<prefix>/<name>.git/**`; repo metadata as
//! `<prefix>/<name>.meta.json`. All ostore credentials stay server-side here.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::error::{ApiError, ApiResult};

#[derive(Clone)]
pub struct Store {
    base: String,
    token: String,
    http: reqwest::Client,
}

impl Store {
    pub fn new(base: String, token: String) -> Self {
        Self {
            base,
            token,
            http: reqwest::Client::new(),
        }
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("{}{}", self.base, path_and_query)
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Authorization", format!("Bearer {}", self.token))
    }

    /// Percent-encode each path segment, preserving '/' separators.
    fn enc_path(rel: &str) -> String {
        rel.split('/')
            .map(urlencoding::encode)
            .collect::<Vec<_>>()
            .join("/")
    }

    async fn fail(resp: reqwest::Response, what: &str) -> ApiError {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let snippet: String = text.chars().take(300).collect();
        if status == reqwest::StatusCode::NOT_FOUND {
            ApiError::not_found(what)
        } else if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
        {
            ApiError::internal(format!(
                "ostore rejected {what} with {status} (check OSTORE_TOKEN scope): {snippet}"
            ))
        } else {
            ApiError::internal(format!("ostore {what} failed with {status}: {snippet}"))
        }
    }

    /// Recursive file listing under `prefix` (root-relative, no leading /).
    /// Returns rel-path (full, from ostore root) -> (size, sha256).
    /// Missing prefix yields an empty map.
    pub async fn list_files(&self, prefix: &str) -> ApiResult<BTreeMap<String, (u64, String)>> {
        let url = self.url("/api/list");
        let resp = self
            .auth(self.http.get(&url).query(&[
                ("path", prefix),
                ("recursive", "1"),
                ("checksums", "1"),
                ("missing_ok", "1"),
                ("fields", "path,type,size,sha256"),
            ]))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore list unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, &format!("list {prefix}")).await);
        }
        #[derive(Deserialize)]
        struct Entry {
            path: String,
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            size: u64,
            #[serde(default)]
            sha256: Option<String>,
        }
        #[derive(Deserialize)]
        struct ListResp {
            #[serde(default)]
            entries: Vec<Entry>,
        }
        let parsed: ListResp = resp
            .json()
            .await
            .map_err(|e| ApiError::internal(format!("bad ostore list response: {e}")))?;
        let mut out = BTreeMap::new();
        for e in parsed.entries {
            if e.kind == "file" {
                out.insert(e.path, (e.size, e.sha256.unwrap_or_default()));
            }
        }
        Ok(out)
    }

    /// Non-recursive listing of the repo prefix directory: names of
    /// `<name>.git` dirs and `<name>.meta.json` files present.
    pub async fn list_top(&self, prefix: &str) -> ApiResult<Vec<(String, String)>> {
        let url = self.url("/api/list");
        let resp = self
            .auth(self.http.get(&url).query(&[
                ("path", prefix),
                ("missing_ok", "1"),
                ("fields", "name,path,type"),
            ]))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore list unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, &format!("list {prefix}")).await);
        }
        #[derive(Deserialize)]
        struct Entry {
            name: String,
            #[serde(rename = "type")]
            kind: String,
        }
        #[derive(Deserialize)]
        struct ListResp {
            #[serde(default)]
            entries: Vec<Entry>,
        }
        let parsed: ListResp = resp
            .json()
            .await
            .map_err(|e| ApiError::internal(format!("bad ostore list response: {e}")))?;
        Ok(parsed.entries.into_iter().map(|e| (e.name, e.kind)).collect())
    }

    /// Stream-download `rel` to `dest` (parent dirs created). Written via a
    /// sibling temp file + rename so a crash never leaves a partial file.
    pub async fn get_to_file(&self, rel: &str, dest: &Path) -> ApiResult<()> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore get {rel} unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Append (not with_extension): `pack-X.pack` and `pack-X.idx` must
        // not collide on the same temp name under parallel downloads.
        let mut tmp_os = dest.as_os_str().to_owned();
        tmp_os.push(".ogit-dl-tmp");
        let tmp = std::path::PathBuf::from(tmp_os);
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut stream = tokio_util::io::StreamReader::new(
            resp.bytes_stream()
                .map_err(|e| std::io::Error::other(e.to_string())),
        );
        tokio::io::copy(&mut stream, &mut file)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, dest).await?;
        Ok(())
    }

    /// Stream-upload local file `src` to ostore path `rel`.
    /// `sha256` (hex of the local content) is sent as X-Content-Sha256 so
    /// ostore verifies integrity on write.
    pub async fn put_file(&self, rel: &str, src: &Path, sha256: &str) -> ApiResult<()> {
        let size = tokio::fs::metadata(src).await?.len();
        let file = tokio::fs::File::open(src).await?;
        let body = reqwest::Body::wrap_stream(ReaderStream::new(file));
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.put(&url))
            .header("X-Content-Sha256", sha256)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(body)
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore put {rel} unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        Ok(())
    }

    pub async fn get_bytes(&self, rel: &str) -> ApiResult<Option<Vec<u8>>> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore get {rel} unreachable: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        Ok(Some(
            resp.bytes()
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .to_vec(),
        ))
    }

    /// Existence + size probe via HEAD (no body transfer). `None` = absent.
    pub async fn head_size(&self, rel: &str) -> ApiResult<Option<u64>> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.head(&url))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore head {rel} unreachable: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        // Read the header directly: `Response::content_length()` reports 0 for
        // HEAD on several HTTP stacks (hyper suppresses the body length), which
        // would make every LFS verify look like a size mismatch.
        let size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| resp.content_length())
            .unwrap_or(0);
        Ok(Some(size))
    }

    /// Stream an object straight through to the caller (no buffering): used by
    /// LFS downloads and large-object serving. `None` = absent.
    pub async fn get_stream(
        &self,
        rel: &str,
    ) -> ApiResult<Option<(u64, axum::body::Body)>> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore get {rel} unreachable: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        let size = resp.content_length().unwrap_or(0);
        let body = axum::body::Body::from_stream(
            resp.bytes_stream()
                .map_err(|e| std::io::Error::other(e.to_string())),
        );
        Ok(Some((size, body)))
    }

    pub async fn put_bytes(&self, rel: &str, data: &[u8]) -> ApiResult<()> {
        use sha2::Digest;
        let sha = hex::encode(sha2::Sha256::digest(data));
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.put(&url))
            .header("X-Content-Sha256", &sha)
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore put {rel} unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, rel).await);
        }
        Ok(())
    }

    /// Batch-write many small objects in one round trip (ostore /api/batch:
    /// ≤256 objects, ≤16 MiB decoded). Used by sync_out for the many-small-
    /// files case (loose git objects); large packs use streaming PUT.
    pub async fn batch_put(&self, objects: &[(String, Vec<u8>)]) -> ApiResult<()> {
        use base64::Engine;
        let objs: Vec<serde_json::Value> = objects
            .iter()
            .map(|(path, data)| {
                serde_json::json!({
                    "path": path,
                    "data_b64": base64::engine::general_purpose::STANDARD.encode(data),
                })
            })
            .collect();
        let url = self.url("/api/batch");
        let resp = self
            .auth(self.http.post(&url))
            .json(&serde_json::json!({ "objects": objs }))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore batch unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, "batch put").await);
        }
        let parsed: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| ApiError::internal(format!("bad ostore batch response: {e}")))?;
        if let Some(failed) = parsed.get("failed").and_then(|v| v.as_array()) {
            if !failed.is_empty() {
                return Err(ApiError::internal(format!(
                    "ostore batch put partially failed: {failed:?}"
                )));
            }
        }
        Ok(())
    }

    /// Idempotent single-file delete.
    pub async fn delete_file(&self, rel: &str) -> ApiResult<()> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.delete(&url).query(&[("idempotent", "1")]))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore delete {rel} unreachable: {e}")))?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(Self::fail(resp, rel).await)
        }
    }

    /// Recursive directory delete (repo removal). Missing dir is Ok.
    pub async fn delete_dir_recursive(&self, rel: &str) -> ApiResult<()> {
        let url = self.url(&format!("/api/files/{}", Self::enc_path(rel)));
        let resp = self
            .auth(self.http.delete(&url).query(&[("recursive", "1")]))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore delete {rel} unreachable: {e}")))?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(Self::fail(resp, rel).await)
        }
    }

    pub async fn move_obj(&self, from: &str, to: &str) -> ApiResult<()> {
        let url = self.url("/api/move");
        let resp = self
            .auth(self.http.post(&url))
            .json(&serde_json::json!({ "from": from, "to": to }))
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("ostore move unreachable: {e}")))?;
        if !resp.status().is_success() {
            return Err(Self::fail(resp, &format!("move {from} -> {to}")).await);
        }
        Ok(())
    }
}

/// Per-repo metadata, stored at `<prefix>/<name>.meta.json` in ostore.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// "public" (world-readable clone/browse) or "private" (token required).
    pub visibility: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub default_branch: String,
}

impl RepoMeta {
    pub fn new(name: &str, description: String, visibility: String, default_branch: String) -> Self {
        let now = Utc::now();
        Self {
            name: name.to_string(),
            description,
            visibility,
            created_at: now,
            updated_at: now,
            default_branch,
        }
    }
    pub fn is_public(&self) -> bool {
        self.visibility == "public"
    }
    pub fn touch(&mut self) {
        self.updated_at = Utc::now();
    }
}

impl Store {
    pub fn meta_rel(&self, prefix: &str, name: &str) -> String {
        format!("{prefix}/{name}.meta.json")
    }

    pub async fn get_meta(&self, prefix: &str, name: &str) -> ApiResult<Option<RepoMeta>> {
        match self.get_bytes(&self.meta_rel(prefix, name)).await? {
            None => Ok(None),
            Some(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).map_err(|e| {
                    ApiError::internal(format!("corrupt meta for {name}: {e}"))
                })?,
            )),
        }
    }

    pub async fn put_meta(&self, prefix: &str, meta: &RepoMeta) -> ApiResult<()> {
        let data = serde_json::to_vec_pretty(meta)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        self.put_bytes(&self.meta_rel(prefix, &meta.name), &data)
            .await
    }

    pub async fn delete_meta(&self, prefix: &str, name: &str) -> ApiResult<()> {
        self.delete_file(&self.meta_rel(prefix, name)).await
    }
}
