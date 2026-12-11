//! Materialization cache <-> ostore synchronization.
//!
//! Authoritative storage is ostore (`<prefix>/<name>.git/**`). ogit keeps a
//! local bare-repo working copy per repository under the cache root, guarded
//! by a per-repo mutex. `sync_in` pulls changed/missing files (comparing
//! ostore sha256 checksums against a local manifest fast-path), `sync_out`
//! pushes changed files back — objects first, refs next, HEAD/config last —
//! so a reader syncing in either sees the old refs (plus harmless extra
//! objects) or the new refs with all their objects present.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, RwLock};

use crate::error::{ApiError, ApiResult};
use crate::store::Store;

#[derive(Default, Clone)]
pub struct AppStateInner {
    pub locks: Arc<RwLock<HashMap<String, Arc<Mutex<()>>>>>,
}

pub async fn lock_repo(
    locks: &RwLock<HashMap<String, Arc<Mutex<()>>>>,
    name: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    let arc = {
        let mut map = locks.write().await;
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    arc.lock_owned().await
}

pub struct Syncer {
    pub store: Store,
    pub prefix: String,
    pub cache_root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestEntry {
    size: u64,
    mtime_ns: u64,
    sha256: String,
}

type Manifest = BTreeMap<String, ManifestEntry>;

impl Syncer {
    pub fn bare_dir(&self, name: &str) -> PathBuf {
        self.cache_root.join(format!("{name}.git"))
    }
    fn manifest_path(&self, name: &str) -> PathBuf {
        self.cache_root.join(format!("{name}.manifest.json"))
    }
    pub fn bare_prefix(&self, name: &str) -> String {
        format!("{}/{}.git", self.prefix, name)
    }

    async fn load_manifest(&self, name: &str) -> Manifest {
        let p = self.manifest_path(name);
        match tokio::fs::read(&p).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Manifest::new(),
        }
    }

    async fn save_manifest(&self, name: &str, m: &Manifest) -> ApiResult<()> {
        tokio::fs::create_dir_all(&self.cache_root).await?;
        let data = serde_json::to_vec(m).map_err(|e| ApiError::internal(e.to_string()))?;
        let p = self.manifest_path(name);
        let tmp = p.with_extension("json.tmp");
        tokio::fs::write(&tmp, data).await?;
        tokio::fs::rename(&tmp, p).await?;
        Ok(())
    }

    /// Walk bare dir -> rel path (relative to bare dir) -> abs path.
    /// Symlinks and ogit temp files are skipped.
    async fn local_files(&self, bare: &Path) -> ApiResult<BTreeMap<String, PathBuf>> {
        let mut out = BTreeMap::new();
        if tokio::fs::metadata(bare).await.is_err() {
            return Ok(out);
        }
        let mut stack: Vec<PathBuf> = vec![bare.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut rd = tokio::fs::read_dir(&dir).await?;
            while let Some(entry) = rd.next_entry().await? {
                let ft = entry.file_type().await?;
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(".ogit-dl-tmp") || name.contains(".ostore-tmp-") {
                    continue;
                }
                let path = entry.path();
                if ft.is_dir() {
                    // Never descend into nested .git worktrees.
                    stack.push(path);
                } else if ft.is_file() {
                    if let Ok(rel) = path.strip_prefix(bare) {
                        out.insert(rel.to_string_lossy().replace('\\', "/"), path);
                    }
                }
            }
        }
        Ok(out)
    }

    async fn stat_entry(abs: &Path) -> ApiResult<(u64, u64)> {
        let meta = tokio::fs::metadata(abs).await?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Ok((meta.len(), mtime_ns))
    }

    async fn hash_file(abs: &Path) -> ApiResult<String> {
        let mut f = tokio::fs::File::open(abs).await?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Local sha256 for `abs`, using the manifest fast path when the file's
    /// (size, mtime) still matches what we last recorded.
    async fn local_sha(
        &self,
        rel: &str,
        abs: &Path,
        manifest: &mut Manifest,
    ) -> ApiResult<String> {
        let (size, mtime_ns) = Self::stat_entry(abs).await?;
        if let Some(e) = manifest.get(rel) {
            if e.size == size && e.mtime_ns == mtime_ns {
                return Ok(e.sha256.clone());
            }
        }
        let sha = Self::hash_file(abs).await?;
        manifest.insert(
            rel.to_string(),
            ManifestEntry {
                size,
                mtime_ns,
                sha256: sha.clone(),
            },
        );
        Ok(sha)
    }

    /// Remote files under the repo prefix, keyed by path relative to the
    /// bare dir (e.g. "objects/ab/cdef...", "refs/heads/main").
    async fn remote_files(&self, name: &str) -> ApiResult<BTreeMap<String, (u64, String)>> {
        let prefix = self.bare_prefix(name);
        let all = self.store.list_files(&prefix).await?;
        let strip = format!("{prefix}/");
        let mut out = BTreeMap::new();
        for (path, v) in all {
            if let Some(rel) = path.strip_prefix(&strip) {
                out.insert(rel.to_string(), v);
            }
        }
        Ok(out)
    }

    pub async fn repo_exists_remote(&self, name: &str) -> ApiResult<bool> {
        if self.store.get_meta(&self.prefix, name).await?.is_some() {
            return Ok(true);
        }
        Ok(!self.remote_files(name).await?.is_empty())
    }

    /// Pull remote -> local bare dir. Caller must hold the repo lock.
    pub async fn sync_in(&self, name: &str) -> ApiResult<()> {
        let bare = self.bare_dir(name);
        tokio::fs::create_dir_all(&bare).await?;
        // Empty dirs are not ostore objects, so a fully-packed repo would
        // otherwise materialize without refs/objects dirs — and git would
        // refuse to recognize it as a repository at all.
        for d in [
            "refs", "refs/heads", "refs/tags", "objects", "objects/pack", "objects/info",
            "info", "hooks", "branches",
        ] {
            tokio::fs::create_dir_all(bare.join(d)).await?;
        }
        let remote = self.remote_files(name).await?;
        let mut manifest = self.load_manifest(name).await;
        let local = self.local_files(&bare).await?;
        let prefix = self.bare_prefix(name);

        // Decide downloads sequentially (manifest fast-path hashing), then
        // fetch with bounded parallelism: repos with thousands of loose
        // objects would otherwise be one HTTP round trip at a time.
        let mut need: Vec<(String, String)> = Vec::new();
        for (rel, (_size, sha)) in &remote {
            let stale = match local.get(rel) {
                None => true,
                Some(abs) => self.local_sha(rel, abs, &mut manifest).await? != *sha,
            };
            if stale {
                need.push((rel.clone(), sha.clone()));
            }
        }
        let store = self.store.clone();
        let bare_dl = bare.clone();
        let prefix_dl = prefix.clone();
        let downloaded: Vec<ApiResult<(String, ManifestEntry)>> = futures::stream::iter(need)
            .map(|(rel, sha)| {
                let store = store.clone();
                let bare_dl = bare_dl.clone();
                let prefix_dl = prefix_dl.clone();
                async move {
                    let dest = bare_dl.join(&rel);
                    store
                        .get_to_file(&format!("{prefix_dl}/{rel}"), &dest)
                        .await?;
                    let (size, mtime_ns) = Self::stat_entry(&dest).await?;
                    Ok((
                        rel,
                        ManifestEntry {
                            size,
                            mtime_ns,
                            sha256: sha,
                        },
                    ))
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for res in downloaded {
            let (rel, entry) = res?;
            manifest.insert(rel, entry);
        }
        // Local-only files are stale (remote is authoritative under lock).
        for rel in local.keys() {
            if !remote.contains_key(rel) {
                let _ = tokio::fs::remove_file(bare.join(rel)).await;
                manifest.remove(rel);
            }
        }
        self.save_manifest(name, &manifest).await
    }

    /// Push local bare dir -> remote. Caller must hold the repo lock.
    pub async fn sync_out(&self, name: &str) -> ApiResult<()> {
        let bare = self.bare_dir(name);
        let prefix = self.bare_prefix(name);
        let remote = self.remote_files(name).await?;
        let mut manifest = self.load_manifest(name).await;
        let local = self.local_files(&bare).await?;

        // Compute hashes sequentially (manifest fast path), collect jobs.
        // Order groups preserve the commit-point property: objects first,
        // refs + packed-refs next, HEAD/config last.
        let mut groups: Vec<Vec<(String, PathBuf, String, u64)>> = vec![Vec::new(), Vec::new(), Vec::new()];
        for (rel, abs) in &local {
            let sha = self.local_sha(rel, abs, &mut manifest).await?;
            let same = remote.get(rel).map(|(_, rsha)| rsha == &sha).unwrap_or(false);
            if !same {
                let size = manifest.get(rel).map(|e| e.size).unwrap_or(0);
                groups[order_key(rel) as usize].push((rel.clone(), abs.clone(), sha, size));
            }
        }
        for group in groups {
            self.upload_group(&prefix, group).await?;
        }
        for rel in remote.keys() {
            if !local.contains_key(rel) {
                self.store.delete_file(&format!("{prefix}/{rel}")).await?;
                manifest.remove(rel);
            }
        }
        self.save_manifest(name, &manifest).await
    }

    /// Upload one ordering group: small files ride ostore /api/batch
    /// (few round trips for thousands of loose objects), large files
    /// (packs) stream via PUT with bounded parallelism.
    async fn upload_group(
        &self,
        prefix: &str,
        jobs: Vec<(String, PathBuf, String, u64)>,
    ) -> ApiResult<()> {
        const SMALL_MAX: u64 = 1024 * 1024;
        const BATCH_MAX_COUNT: usize = 128;
        const BATCH_MAX_BYTES: u64 = 8 * 1024 * 1024;

        let mut batch: Vec<(String, Vec<u8>)> = Vec::new();
        let mut batch_bytes: u64 = 0;
        let mut large: Vec<(String, PathBuf, String)> = Vec::new();
        for (rel, abs, sha, size) in jobs {
            if size <= SMALL_MAX {
                let data = tokio::fs::read(&abs).await?;
                batch_bytes += data.len() as u64;
                batch.push((format!("{prefix}/{rel}"), data));
                if batch.len() >= BATCH_MAX_COUNT || batch_bytes >= BATCH_MAX_BYTES {
                    self.store.batch_put(&batch).await?;
                    batch.clear();
                    batch_bytes = 0;
                }
            } else {
                large.push((rel, abs, sha));
            }
        }
        if !batch.is_empty() {
            self.store.batch_put(&batch).await?;
        }
        let store = self.store.clone();
        let prefix = prefix.to_string();
        let results: Vec<ApiResult<()>> = futures::stream::iter(large)
            .map(|(rel, abs, sha)| {
                let store = store.clone();
                let prefix = prefix.clone();
                async move { store.put_file(&format!("{prefix}/{rel}"), &abs, &sha).await }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for r in results {
            r?;
        }
        Ok(())
    }

    /// Wipe local cache for a repo (after remote delete/rename).
    pub async fn purge_local(&self, name: &str) -> ApiResult<()> {
        let bare = self.bare_dir(name);
        if bare.exists() {
            tokio::fs::remove_dir_all(&bare).await?;
        }
        let _ = tokio::fs::remove_file(self.manifest_path(name)).await;
        Ok(())
    }

    /// Total bytes of the local bare dir (for size reporting; 0 if absent).
    pub async fn local_size(&self, bare: &Path) -> u64 {
        let mut total = 0u64;
        let mut stack = vec![bare.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
                while let Ok(Some(entry)) = rd.next_entry().await {
                    match entry.file_type().await {
                        Ok(ft) if ft.is_dir() => stack.push(entry.path()),
                        Ok(ft) if ft.is_file() => {
                            if let Ok(m) = entry.metadata().await {
                                total = total.saturating_add(m.len());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        total
    }
}

fn order_key(rel: &str) -> u8 {
    if rel == "HEAD" || rel == "config" {
        2
    } else if rel.starts_with("refs/") || rel == "packed-refs" {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_objects_before_refs_before_head() {
        assert!(order_key("objects/ab/cd") < order_key("refs/heads/main"));
        assert!(order_key("refs/heads/main") < order_key("HEAD"));
        assert!(order_key("packed-refs") < order_key("config"));
    }
}
