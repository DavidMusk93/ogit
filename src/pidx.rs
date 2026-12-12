//! FFI to the vendored pidx/pgraph C libraries (DavidMusk93/pidx v0.1.0,
//! see vendor/pidx/PROVENANCE.md). Per-commit immutable snapshots are
//! built from one `git cat-file --batch` pass and cached on disk:
//! `{cache}/.inverted/<repo>/<sha>.pidx` (BM25 inverted index) and
//! `{cache}/.graph/<repo>/<sha>.pgr` (CSR/CSC import graph), both keyed
//! by commit SHA and sharing the same docid space (paths sorted).
//!
//! The C reader is mmap-backed and thread-safe for concurrent queries
//! with distinct scratches; each search here creates its own scratch.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_float, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::{ApiError, ApiResult};
use crate::gitx::{exec_raw, rand_suffix, resolve_commit};

const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_INDEX_FILES: usize = 20_000;
const MAX_TOTAL_BYTES: usize = 96 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 240;
const MAX_DOC_LINES: usize = 20_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct CHit {
    docid: u32,
    score: f32,
}

#[allow(non_snake_case)]
mod ffi {
    use super::*;
    pub enum Builder {}
    pub enum Reader {}
    pub enum Scratch {}
    pub enum GBuilder {}
    pub enum GReader {}
    extern "C" {
        pub fn pidx_builder_new(flags: c_uint) -> *mut Builder;
        pub fn pidx_builder_add_doc(
            b: *mut Builder,
            path: *const c_char,
            path_len: u32,
            payload: *const c_void,
            payload_len: u32,
            text: *const c_char,
            text_len: usize,
            out_docid: *mut u32,
        ) -> c_int;
        pub fn pidx_builder_finish(b: *mut Builder, path: *const c_char) -> c_int;
        pub fn pidx_open(
            path: *const c_char,
            flags: c_uint,
            err: *mut c_int,
        ) -> *mut Reader;
        pub fn pidx_close(r: *mut Reader);
        pub fn pidx_doc_count(r: *const Reader) -> u64;
        pub fn pidx_doc(
            r: *const Reader,
            docid: u32,
            path: *mut *const c_char,
            path_len: *mut u32,
            payload: *mut *const c_void,
            payload_len: *mut u32,
            token_len: *mut u32,
        ) -> c_int;
        pub fn pidx_scratch_new() -> *mut Scratch;
        pub fn pidx_scratch_free(s: *mut Scratch);
        pub fn pidx_search(
            r: *mut Reader,
            s: *mut Scratch,
            query: *const c_char,
            k: u32,
            out: *mut CHit,
            n_out: *mut u32,
        ) -> c_int;
        pub fn pidx_doc_term_lines(
            r: *mut Reader,
            s: *mut Scratch,
            term: *const c_char,
            docid: u32,
            lines: *mut u32,
            cap: u32,
            n_out: *mut u32,
        ) -> c_int;

        pub fn pgraph_builder_new(n_nodes: u32, with_weights: c_int) -> *mut GBuilder;
        pub fn pgraph_builder_add_edge(
            b: *mut GBuilder,
            src: u32,
            dst: u32,
            weight: c_float,
        ) -> c_int;
        pub fn pgraph_builder_finish(b: *mut GBuilder, path: *const c_char) -> c_int;
        pub fn pgraph_open(
            path: *const c_char,
            flags: c_uint,
            err: *mut c_int,
        ) -> *mut GReader;
        pub fn pgraph_close(g: *mut GReader);
        pub fn pgraph_node_count(g: *const GReader) -> u32;
        pub fn pgraph_out_neighbors(
            g: *const GReader,
            node: u32,
            dsts: *mut *const u32,
            n: *mut u32,
            weights: *mut *const c_float,
        ) -> c_int;
        pub fn pgraph_in_neighbors(
            g: *const GReader,
            node: u32,
            srcs: *mut *const u32,
            n: *mut u32,
            weights: *mut *const c_float,
        ) -> c_int;
    }
}

// ------------------------------------------------------------ doc list

pub struct DocFile {
    pub path: String,
    pub oid: String,
}

/// Canonical doc list for a commit: same filter as the index builders,
/// sorted by path. Docids in both .pidx and .pgr snapshots index into
/// this list — the alignment contract between search and graph.
pub async fn doc_list(
    git_bin: &str,
    bare: &Path,
    sha: &str,
) -> ApiResult<Vec<DocFile>> {
    let ls = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            bare.to_string_lossy().to_string(),
            "ls-tree".to_string(),
            "-r".to_string(),
            "-l".to_string(),
            "-z".to_string(),
            sha.to_string(),
        ],
        32 * 1024 * 1024,
        60,
    )
    .await?;
    if !ls.success && !ls.truncated {
        return Err(ApiError::internal(format!(
            "git ls-tree failed: {}",
            ls.stderr.trim()
        )));
    }
    let mut docs: Vec<DocFile> = Vec::new();
    let mut queued_bytes = 0usize;
    for rec in ls.stdout.split(|b| *b == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab]);
        let path = String::from_utf8_lossy(&rec[tab + 1..]).to_string();
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 || parts[1] != "blob" {
            continue;
        }
        let size: usize = parts[3].parse().unwrap_or(0);
        if size <= MAX_FILE_BYTES
            && docs.len() < MAX_INDEX_FILES
            && queued_bytes + size <= MAX_TOTAL_BYTES
        {
            queued_bytes += size;
            docs.push(DocFile {
                path,
                oid: parts[2].to_string(),
            });
        }
    }
    docs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(docs)
}

async fn batch_read_texts(
    git_bin: &str,
    bare: &Path,
    docs: &[DocFile],
) -> ApiResult<Vec<Option<String>>> {
    if docs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new(git_bin);
    cmd.args([
        "--git-dir",
        &bare.to_string_lossy(),
        "cat-file",
        "--batch",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot spawn git cat-file: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let mut input = String::with_capacity(docs.len() * 42);
    for d in docs {
        input.push_str(&d.oid);
        input.push('\n');
    }
    let write_task = tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let mut out_buf = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        stdout.read_to_end(&mut out_buf),
    )
    .await;
    let _ = write_task.await;
    let _ = child.wait().await;

    let mut results = Vec::with_capacity(docs.len());
    let mut pos = 0usize;
    for _ in docs {
        if pos >= out_buf.len() {
            results.push(None);
            continue;
        }
        let Some(nl) = out_buf[pos..].iter().position(|b| *b == b'\n') else {
            results.push(None);
            break;
        };
        let header = String::from_utf8_lossy(&out_buf[pos..pos + nl]);
        pos += nl + 1;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() >= 3 && parts[1] == "blob" {
            let sz: usize = parts[2].parse().unwrap_or(0);
            if pos + sz <= out_buf.len() {
                let slice = &out_buf[pos..pos + sz];
                pos += sz;
                if pos < out_buf.len() && out_buf[pos] == b'\n' {
                    pos += 1;
                }
                let binary = slice.iter().take(4096).any(|b| *b == 0);
                results.push(if binary {
                    None
                } else {
                    std::str::from_utf8(slice).ok().map(str::to_string)
                });
                continue;
            }
            results.push(None);
            break;
        }
        results.push(None);
    }
    Ok(results)
}

fn line_preview_payload(text: &str) -> String {
    text.lines()
        .take(MAX_DOC_LINES)
        .map(|l| l.chars().take(MAX_LINE_CHARS).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------ pidx build

fn inverted_path(cache_root: &Path, repo: &str, sha: &str) -> PathBuf {
    cache_root
        .join(".inverted")
        .join(repo)
        .join(format!("{sha}.pidx"))
}

fn graph_path(cache_root: &Path, repo: &str, sha: &str) -> PathBuf {
    cache_root
        .join(".graph")
        .join(repo)
        .join(format!("{sha}.pgr"))
}

async fn prune_stale(dir: &Path, keep_name: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if (name.ends_with(".pidx") || name.ends_with(".pgr")) && name != keep_name {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Build (or reuse) the .pidx snapshot for `rev`. Returns the snapshot
/// path and the canonical doc list (for graph alignment).
pub async fn ensure_index(
    git_bin: &str,
    cache_root: &Path,
    repo: &str,
    bare: &Path,
    rev: &str,
) -> ApiResult<(PathBuf, String, Vec<DocFile>)> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let docs = doc_list(git_bin, bare, &sha).await?;
    let cpath = inverted_path(cache_root, repo, &sha);
    if cpath.exists() {
        return Ok((cpath, sha, docs));
    }
    let texts = batch_read_texts(git_bin, bare, &docs).await?;
    let parent = cpath.parent().expect("cache path parent");
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| ApiError::internal(format!("create inverted dir: {e}")))?;
    let tmp = parent.join(format!("{sha}.pidx.tmp.{}", rand_suffix()));
    build_pidx_file(&docs, &texts, &tmp)?;
    tokio::fs::rename(&tmp, &cpath)
        .await
        .map_err(|e| ApiError::internal(format!("rename inverted index: {e}")))?;
    prune_stale(parent, &format!("{sha}.pidx")).await;
    Ok((cpath, sha, docs))
}

fn cstring(path: &Path) -> std::ffi::CString {
    std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .expect("cache path without NUL")
}

fn build_pidx_file(docs: &[DocFile], texts: &[Option<String>], out: &Path) -> ApiResult<()> {
    unsafe {
        let b = ffi::pidx_builder_new(0);
        if b.is_null() {
            return Err(ApiError::internal("pidx_builder_new failed"));
        }
        let mut rc = 0;
        for (doc, text) in docs.iter().zip(texts.iter()) {
            let text = text.as_deref().unwrap_or("");
            let payload = line_preview_payload(text);
            let mut id: u32 = 0;
            rc = ffi::pidx_builder_add_doc(
                b,
                doc.path.as_ptr() as *const c_char,
                doc.path.len() as u32,
                payload.as_ptr() as *const c_void,
                payload.len() as u32,
                text.as_ptr() as *const c_char,
                text.len(),
                &mut id,
            );
            if rc != 0 {
                break;
            }
        }
        if rc == 0 {
            let cpath = cstring(out);
            rc = ffi::pidx_builder_finish(b, cpath.as_ptr());
        } else {
            // free builder on the error path (finish would leak it)
            ffi::pidx_builder_finish(b, cstring(out).as_ptr());
        }
        if rc != 0 {
            return Err(ApiError::internal(format!(
                "pidx build failed (rc={rc})"
            )));
        }
    }
    Ok(())
}

// ------------------------------------------------------------ pidx query

struct Reader {
    ptr: *mut ffi::Reader,
}
impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { ffi::pidx_close(self.ptr) }
    }
}

// The C reader is read-only after open; concurrent queries use distinct
// scratches (created per search call below).
unsafe impl Send for Reader {}
unsafe impl Sync for Reader {}

pub struct SearchHit {
    pub docid: u32,
    pub score: f32,
}

pub struct IndexHandle {
    reader: Reader,
    commit: String,
    docs: Vec<DocFile>,
}

impl IndexHandle {
    pub fn commit(&self) -> &str {
        &self.commit
    }
    pub fn docs(&self) -> &[DocFile] {
        &self.docs
    }
    pub fn indexed_files(&self) -> usize {
        self.docs.len()
    }

    pub fn open(path: &Path, commit: String, docs: Vec<DocFile>) -> ApiResult<Self> {
        unsafe {
            let mut err: c_int = 0;
            let ptr = ffi::pidx_open(cstring(path).as_ptr(), 0, &mut err);
            if ptr.is_null() {
                return Err(ApiError::internal(format!(
                    "pidx_open failed (err={err})"
                )));
            }
            Ok(Self {
                reader: Reader { ptr },
                commit,
                docs,
            })
        }
    }

    fn doc_parts(&self, docid: u32) -> ApiResult<(String, String)> {
        unsafe {
            let mut path: *const c_char = std::ptr::null();
            let mut path_len: u32 = 0;
            let mut payload: *const c_void = std::ptr::null();
            let mut payload_len: u32 = 0;
            let rc = ffi::pidx_doc(
                self.reader.ptr,
                docid,
                &mut path,
                &mut path_len,
                &mut payload,
                &mut payload_len,
                std::ptr::null_mut(),
            );
            if rc != 0 || path.is_null() {
                return Err(ApiError::internal(format!("pidx_doc rc={rc}")));
            }
            let p = std::str::from_utf8(std::slice::from_raw_parts(
                path as *const u8,
                path_len as usize,
            ))
            .unwrap_or("")
            .to_string();
            let pay = if payload.is_null() {
                String::new()
            } else {
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    payload as *const u8,
                    payload_len as usize,
                ))
                .into_owned()
            };
            Ok((p, pay))
        }
    }

    pub fn search(&self, query: &str, k: u32) -> ApiResult<Vec<SearchHit>> {
        unsafe {
            let scratch = ffi::pidx_scratch_new();
            if scratch.is_null() {
                return Err(ApiError::internal("pidx_scratch_new failed"));
            }
            let mut hits = vec![
                CHit {
                    docid: 0,
                    score: 0.0
                };
                k as usize
            ];
            let mut n_out: u32 = 0;
            let q = std::ffi::CString::new(query)
                .map_err(|_| ApiError::bad_request("INVALID_QUERY", "search query must not contain NUL"))?;
            let rc = ffi::pidx_search(
                self.reader.ptr,
                scratch,
                q.as_ptr(),
                k,
                hits.as_mut_ptr(),
                &mut n_out,
            );
            ffi::pidx_scratch_free(scratch);
            if rc != 0 {
                return Err(ApiError::internal(format!("pidx_search rc={rc}")));
            }
            hits.truncate(n_out as usize);
            Ok(hits
                .into_iter()
                .map(|h| SearchHit {
                    docid: h.docid,
                    score: h.score,
                })
                .collect())
        }
    }

    pub fn term_lines(&self, term: &str, docid: u32) -> ApiResult<Vec<u32>> {
        unsafe {
            let scratch = ffi::pidx_scratch_new();
            if scratch.is_null() {
                return Err(ApiError::internal("pidx_scratch_new failed"));
            }
            let mut lines = vec![0u32; 64];
            let mut n_out: u32 = 0;
            let t = std::ffi::CString::new(term)
                .map_err(|_| ApiError::bad_request("INVALID_QUERY", "term must not contain NUL"))?;
            let rc = ffi::pidx_doc_term_lines(
                self.reader.ptr,
                scratch,
                t.as_ptr(),
                docid,
                lines.as_mut_ptr(),
                lines.len() as u32,
                &mut n_out,
            );
            ffi::pidx_scratch_free(scratch);
            if rc != 0 {
                return Err(ApiError::internal(format!(
                    "pidx_doc_term_lines rc={rc}"
                )));
            }
            lines.truncate(n_out as usize);
            Ok(lines)
        }
    }
}

/// Query-term views for display (`terms` in the JSON response), mirroring
/// the C tokenizer: full lowercase + snake parts + camel parts.
pub fn query_views(query: &str) -> Vec<String> {
    fn lower(s: &str) -> String {
        s.chars().map(|c| c.to_ascii_lowercase()).collect()
    }
    fn camel_parts(s: &str) -> Vec<String> {
        let b: Vec<char> = s.chars().collect();
        let mut starts = vec![0usize];
        for i in 1..b.len() {
            let prev = b[i - 1];
            let cur = b[i];
            let next_lower = i + 1 < b.len() && b[i + 1].is_ascii_lowercase();
            let boundary = (((prev.is_ascii_lowercase() || prev.is_ascii_digit())
                && cur.is_ascii_uppercase())
                || (prev.is_ascii_uppercase()
                    && cur.is_ascii_uppercase()
                    && next_lower));
            if boundary {
                starts.push(i);
            }
        }
        starts
            .iter()
            .enumerate()
            .map(|(k, &st)| {
                let en = if k + 1 < starts.len() {
                    starts[k + 1]
                } else {
                    b.len()
                };
                b[st..en].iter().collect::<String>()
            })
            .collect()
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.is_empty() {
            return;
        }
        let raw = std::mem::take(cur);
        let mut push = |v: String, out: &mut Vec<String>| {
            if v.chars().count() >= 2 && v.chars().count() <= 64 && !out.contains(&v) {
                out.push(v);
            }
        };
        push(lower(&raw), out);
        let parts: Vec<&str> = raw.split('_').collect();
        for (idx, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            if !(idx == 0 && parts.len() == 1) {
                push(lower(part), out);
            }
            let segs = camel_parts(part);
            if segs.len() > 1 {
                for seg in segs {
                    push(lower(&seg), out);
                }
            }
        }
    };
    for c in query.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

pub async fn get_or_open_index(
    git_bin: &str,
    cache_root: &Path,
    repo: &str,
    bare: &Path,
    rev: &str,
) -> ApiResult<IndexHandle> {
    let (path, sha, docs) = ensure_index(git_bin, cache_root, repo, bare, rev).await?;
    IndexHandle::open(&path, sha, docs)
}

/// Render a token query in the established search JSON shape, ranked by
/// the C BM25 engine. `path_filter` restricts by path prefix.
pub async fn search_json(
    git_bin: &str,
    cache_root: &Path,
    repo: &str,
    bare: &Path,
    rev: &str,
    query: &str,
    path_filter: Option<&str>,
) -> ApiResult<Value> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ApiError::bad_request(
            "INVALID_QUERY",
            "search query must not be empty",
        ));
    }
    let handle = get_or_open_index(git_bin, cache_root, repo, bare, rev).await?;
    // Ask the C engine for more docs than we render: path filtering and
    // per-doc caps are applied here, matching the old 1000-match budget.
    let hits = handle.search(q, 512)?;
    let terms = query_views(q);
    const MAX_TOTAL: usize = 1000;
    const MAX_PER_FILE: usize = 200;
    let mut total = 0usize;
    let mut truncated = false;
    let mut results: Vec<Value> = Vec::new();
    for hit in hits {
        if total >= MAX_TOTAL {
            truncated = true;
            break;
        }
        let (path, payload) = handle.doc_parts(hit.docid)?;
        if let Some(pf) = path_filter.filter(|s| !s.is_empty()) {
            if !path.starts_with(pf) {
                continue;
            }
        }
        let preview_lines: Vec<&str> = payload.split('\n').collect();
        let mut line_set: Vec<u32> = Vec::new();
        for term in &terms {
            for l in handle.term_lines(term, hit.docid)? {
                if l >= 1 && !line_set.contains(&l) {
                    line_set.push(l);
                }
            }
        }
        line_set.sort_unstable();
        if line_set.len() > MAX_PER_FILE {
            truncated = true;
            line_set.truncate(MAX_PER_FILE);
        }
        let matches: Vec<Value> = line_set
            .iter()
            .map(|&l| {
                json!({
                    "line": l,
                    "text": preview_lines.get((l - 1) as usize).copied().unwrap_or("").chars().take(400).collect::<String>(),
                })
            })
            .collect();
        total += matches.len();
        results.push(json!({
            "path": path,
            "score": ((hit.score * 10000.0).round() / 10000.0) as f64,
            "matches": matches,
        }));
        if total >= MAX_TOTAL {
            truncated = true;
            break;
        }
    }
    // docs whose hits were all path-only (no content lines) are dropped
    // from results but still counted in indexed_files.
    Ok(json!({
        "query": q,
        "terms": terms,
        "engine": "pidx-bm25",
        "commit": handle.commit(),
        "indexed_files": handle.indexed_files(),
        "total": total,
        "truncated": truncated,
        "results": results,
    }))
}

// ------------------------------------------------------------ pgraph build

/// Build (or reuse) the .pgr CSR/CSC snapshot for `sha` over `docs`
/// (canonical list from the index builder). Edges are (src_path,
/// dst_path) pairs; unknown paths are ignored.
pub async fn ensure_graph(
    cache_root: &Path,
    repo: &str,
    sha: &str,
    docs: &[DocFile],
    edges: &[(String, String)],
) -> ApiResult<PathBuf> {
    let cpath = graph_path(cache_root, repo, sha);
    if cpath.exists() {
        return Ok(cpath);
    }
    let id_of: BTreeMap<&str, u32> = docs
        .iter()
        .enumerate()
        .map(|(i, d)| (d.path.as_str(), i as u32))
        .collect();
    let parent = cpath.parent().expect("cache path parent");
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| ApiError::internal(format!("create graph dir: {e}")))?;
    let tmp = parent.join(format!("{sha}.pgr.tmp.{}", rand_suffix()));
    unsafe {
        let b = ffi::pgraph_builder_new(docs.len() as u32, 0);
        if b.is_null() {
            return Err(ApiError::internal("pgraph_builder_new failed"));
        }
        let mut rc = 0;
        for (src, dst) in edges {
            if let (Some(&s), Some(&d)) = (id_of.get(src.as_str()), id_of.get(dst.as_str())) {
                rc = ffi::pgraph_builder_add_edge(b, s, d, 1.0);
                if rc != 0 {
                    break;
                }
            }
        }
        if rc == 0 {
            rc = ffi::pgraph_builder_finish(b, cstring(&tmp).as_ptr());
        } else {
            ffi::pgraph_builder_finish(b, cstring(&tmp).as_ptr());
        }
        if rc != 0 {
            return Err(ApiError::internal(format!(
                "pgraph build failed (rc={rc})"
            )));
        }
    }
    tokio::fs::rename(&tmp, &cpath)
        .await
        .map_err(|e| ApiError::internal(format!("rename graph: {e}")))?;
    prune_stale(parent, &format!("{sha}.pgr")).await;
    Ok(cpath)
}

/// Load full CSR+CSC adjacency (docid space) from a .pgr snapshot.
pub fn load_adjacency(path: &Path) -> ApiResult<(Vec<Vec<u32>>, Vec<Vec<u32>>)> {
    unsafe {
        let mut err: c_int = 0;
        let g = ffi::pgraph_open(cstring(path).as_ptr(), 0, &mut err);
        if g.is_null() {
            return Err(ApiError::internal(format!("pgraph_open err={err}")));
        }
        let n = ffi::pgraph_node_count(g);
        let mut out_adj: Vec<Vec<u32>> = Vec::with_capacity(n as usize);
        let mut in_adj: Vec<Vec<u32>> = Vec::with_capacity(n as usize);
        for node in 0..n {
            let (mut vals, mut cnt): (*const u32, u32) = (std::ptr::null(), 0);
            let rc = ffi::pgraph_out_neighbors(g, node, &mut vals, &mut cnt, std::ptr::null_mut());
            if rc != 0 {
                ffi::pgraph_close(g);
                return Err(ApiError::internal("pgraph_out_neighbors failed"));
            }
            out_adj.push(if cnt == 0 || vals.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(vals, cnt as usize).to_vec()
            });
            let rc = ffi::pgraph_in_neighbors(g, node, &mut vals, &mut cnt, std::ptr::null_mut());
            if rc != 0 {
                ffi::pgraph_close(g);
                return Err(ApiError::internal("pgraph_in_neighbors failed"));
            }
            in_adj.push(if cnt == 0 || vals.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(vals, cnt as usize).to_vec()
            });
        }
        ffi::pgraph_close(g);
        Ok((out_adj, in_adj))
    }
}
