//! Inverted index for code search: per-commit term -> postings, BM25 ranking.
//!
//! The legacy search path shelled out to `git grep` on every request
//! (O(repo) subprocess work, unranked results in tree order). This engine
//! builds a persistent inverted index once per commit — cached on disk at
//! `{cache_root}/.inverted/<repo>/<sha>.json`, keyed by commit SHA so a new
//! commit can never serve stale postings — and answers token queries from
//! memory with BM25 scores.
//!
//! Tokenization deliberately emits three views of every identifier:
//!
//! ```text
//! +--------------------------------------------------------------+
//! | layer: tokenization                                          |
//! | raw token  computeMagicNumber / compute_magic                |
//! +--------------------------------------------------------------+
//!                          |
//!                          v
//! +--------------------------------------------------------------+
//! | full lowercase form  computemagicnumber / compute_magic      |
//! | snake_case parts     compute, magic                          |
//! | camelCase parts      compute, magic, number                  |
//! +--------------------------------------------------------------+
//!                          |
//!                          v
//! +--------------------------------------------------------------+
//! | postings: term -> [(doc, term_freq, [line_no, ..]), ..]      |
//! | doc lengths + line previews ride along for BM25 + snippets   |
//! +--------------------------------------------------------------+
//! ```
//!
//! Query semantics: AND over query terms (a doc must contain every term),
//! BM25-ranked; matching lines are the union of posting lines. Regex and
//! case-sensitive searches keep the exact `git grep` path in
//! [`crate::gitx::search_json`] — the index is a ranking accelerator for the
//! common token-query case, not a regex engine.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::{ApiError, ApiResult};
use crate::gitx::{exec_raw, rand_suffix, resolve_commit};

/// Skip blobs larger than this (mirrors the intel indexer's bound).
const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_INDEX_FILES: usize = 20_000;
const MAX_TOTAL_BYTES: usize = 96 * 1024 * 1024;
/// Cap stored lines per posting so a token like `fn` cannot bloat the index.
const MAX_POSTING_LINES: usize = 64;
/// Cap line previews kept per document (first N lines, 240 chars each).
const MAX_DOC_LINES: usize = 20_000;
const MAX_LINE_CHARS: usize = 240;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocEntry {
    pub path: String,
    /// Total emitted terms (all views) — the BM25 document length.
    pub len: usize,
    /// Truncated line previews, index = line_no - 1.
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Posting {
    pub doc: usize,
    pub tf: usize,
    pub lines: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvertedIndex {
    pub commit: String,
    pub indexed_files: usize,
    pub total_bytes: u64,
    /// Mean document length for BM25 normalization.
    pub avg_len: f64,
    pub docs: Vec<DocEntry>,
    pub postings: BTreeMap<String, Vec<Posting>>,
}

impl InvertedIndex {
    pub fn new(commit: String) -> Self {
        Self {
            commit,
            indexed_files: 0,
            total_bytes: 0,
            avg_len: 0.0,
            docs: Vec::new(),
            postings: BTreeMap::new(),
        }
    }

    /// Add one text document. Path tokens are indexed too, with the same
    /// views as content tokens, so `src/helper.rs` finds query `helper`.
    pub fn add_document(&mut self, path: &str, text: &str) {
        let doc_id = self.docs.len();
        let mut term_freq: HashMap<String, usize> = HashMap::new();
        let mut term_lines: HashMap<String, Vec<usize>> = HashMap::new();
        let mut len = 0usize;

        let consume = |terms: Vec<String>,
                           line_no: usize,
                           freq: &mut HashMap<String, usize>,
                           lines: &mut HashMap<String, Vec<usize>>,
                           len: &mut usize| {
            for t in terms {
                if t.len() < 2 {
                    continue;
                }
                *len += 1;
                *freq.entry(t.clone()).or_insert(0) += 1;
                let v = lines.entry(t).or_default();
                if v.last() != Some(&line_no) && v.len() < MAX_POSTING_LINES {
                    v.push(line_no);
                }
            }
        };

        for t in tokenize(path) {
            consume(vec![t], 0, &mut term_freq, &mut term_lines, &mut len);
        }
        let mut previews: Vec<String> = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if i >= MAX_DOC_LINES {
                break;
            }
            previews.push(line.chars().take(MAX_LINE_CHARS).collect());
            let terms = tokenize(line);
            consume(terms, i + 1, &mut term_freq, &mut term_lines, &mut len);
        }

        for (term, tf) in term_freq {
            let lines = term_lines.remove(&term).unwrap_or_default();
            self.postings.entry(term).or_default().push(Posting {
                doc: doc_id,
                tf,
                lines,
            });
        }
        self.docs.push(DocEntry {
            path: path.to_string(),
            len,
            lines: previews,
        });
    }

    pub fn finish(&mut self) {
        self.indexed_files = self.docs.len();
        let total_len: usize = self.docs.iter().map(|d| d.len).sum();
        self.avg_len = if self.docs.is_empty() {
            0.0
        } else {
            total_len as f64 / self.docs.len() as f64
        };
    }

    /// BM25-score a token query. Returns ranked `(doc_id, score)` pairs.
    pub fn search_bm25(&self, query_terms: &[String]) -> Vec<(usize, f64)> {
        let n_docs = self.docs.len() as f64;
        if n_docs == 0.0 || query_terms.is_empty() {
            return Vec::new();
        }
        // AND semantics: intersect posting doc sets term by term.
        let mut candidates: Option<HashSet<usize>> = None;
        for term in query_terms {
            let Some(postings) = self.postings.get(term) else {
                return Vec::new();
            };
            let docs: HashSet<usize> = postings.iter().map(|p| p.doc).collect();
            candidates = Some(match candidates {
                None => docs,
                Some(prev) => prev.intersection(&docs).copied().collect(),
            });
            if candidates.as_ref().is_some_and(|c| c.is_empty()) {
                return Vec::new();
            }
        }
        let Some(candidates) = candidates else {
            return Vec::new();
        };

        let avg_len = if self.avg_len > 0.0 {
            self.avg_len
        } else {
            1.0
        };
        let mut scored: Vec<(usize, f64)> = Vec::with_capacity(candidates.len());
        for doc in candidates {
            let doc_len = self.docs[doc].len.max(1) as f64;
            let mut score = 0.0f64;
            for term in query_terms {
                let postings = &self.postings[term];
                let df = postings.len() as f64;
                let idf = (1.0 + (n_docs - df + 0.5) / (df + 0.5)).ln();
                if let Some(p) = postings.iter().find(|p| p.doc == doc) {
                    let tf = p.tf as f64;
                    score += idf * (tf * (BM25_K1 + 1.0))
                        / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * doc_len / avg_len));
                }
            }
            scored.push((doc, score));
        }
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| self.docs[a.0].path.cmp(&self.docs[b.0].path))
        });
        scored
    }

    /// Render a query in the same shape as `gitx::search_json`, ranked by
    /// BM25, with engine provenance fields appended.
    pub fn search_json(&self, raw_query: &str, path_filter: Option<&str>) -> Value {
        let mut terms: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for t in tokenize(raw_query) {
            if t.len() >= 2 && seen.insert(t.clone()) {
                terms.push(t);
            }
        }
        const MAX_TOTAL: usize = 1000;
        const MAX_PER_FILE: usize = 200;

        let mut ranked = self.search_bm25(&terms);
        if let Some(pf) = path_filter.filter(|s| !s.is_empty()) {
            ranked.retain(|(doc, _)| self.docs[*doc].path.starts_with(pf));
        }

        let mut total = 0usize;
        let mut truncated = false;
        let mut results: Vec<Value> = Vec::new();
        for (doc_id, score) in ranked {
            if total >= MAX_TOTAL {
                truncated = true;
                break;
            }
            let doc = &self.docs[doc_id];
            let mut line_nos: BTreeSet<usize> = BTreeSet::new();
            for term in &terms {
                if let Some(postings) = self.postings.get(term) {
                    if let Some(p) = postings.iter().find(|p| p.doc == doc_id) {
                        line_nos.extend(p.lines.iter().copied());
                    }
                }
            }
            // Path-only hits (line 0) have no content line to show.
            line_nos.retain(|&l| l >= 1);
            let matches: Vec<Value> = line_nos
                .iter()
                .take(MAX_PER_FILE)
                .map(|&l| {
                    json!({
                        "line": l,
                        "text": doc.lines.get(l - 1).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            if matches.len() < line_nos.len() {
                truncated = true;
            }
            total += matches.len();
            results.push(json!({
                "path": doc.path,
                "score": (score * 10000.0).round() / 10000.0,
                "matches": matches,
            }));
            if total >= MAX_TOTAL {
                truncated = true;
                break;
            }
        }

        json!({
            "query": raw_query,
            "terms": terms,
            "engine": "inverted-index-bm25",
            "commit": self.commit,
            "indexed_files": self.indexed_files,
            "total": total,
            "truncated": truncated,
            "results": results,
        })
    }
}

/// Emit the full lowercase form plus snake_case and camelCase parts of
/// every alphanumeric/underscore run in `text`.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.is_empty() {
            return;
        }
        let raw = std::mem::take(cur);
        out.push(raw.to_lowercase());
        for part in raw.split('_') {
            if part.is_empty() {
                continue;
            }
            for sub in split_camel(part) {
                let s = sub.to_lowercase();
                if s != raw.to_lowercase() {
                    out.push(s);
                }
            }
        }
    };
    for c in text.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn split_camel(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for i in 1..bytes.len() {
        let prev = bytes[i - 1];
        let cur = bytes[i];
        let next = bytes.get(i + 1).copied();
        let boundary = (prev.is_ascii_lowercase() || prev.is_ascii_digit())
            && cur.is_ascii_uppercase()
            || (prev.is_ascii_uppercase()
                && cur.is_ascii_uppercase()
                && next.map(|n| n.is_ascii_lowercase()).unwrap_or(false));
        if boundary {
            parts.push(&s[start..i]);
            start = i;
        }
    }
    parts.push(&s[start..]);
    parts
}

// ------------------------------------------------------------- disk cache

fn cache_path(cache_root: &Path, repo: &str, sha: &str) -> PathBuf {
    cache_root
        .join(".inverted")
        .join(repo)
        .join(format!("{sha}.json"))
}

pub async fn get_or_build_index(
    git_bin: &str,
    cache_root: &Path,
    repo: &str,
    bare: &Path,
    rev: &str,
) -> ApiResult<InvertedIndex> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let cpath = cache_path(cache_root, repo, &sha);
    if let Ok(bytes) = tokio::fs::read(&cpath).await {
        if let Ok(idx) = serde_json::from_slice::<InvertedIndex>(&bytes) {
            if idx.commit == sha {
                return Ok(idx);
            }
        }
    }
    let mut idx = build_index(git_bin, bare, &sha).await?;
    idx.finish();
    if let Some(parent) = cpath.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Ok(encoded) = serde_json::to_vec(&idx) {
        let tmp = cpath.with_extension(format!("json.tmp.{}", rand_suffix()));
        if tokio::fs::write(&tmp, &encoded).await.is_ok()
            && tokio::fs::rename(&tmp, &cpath).await.is_ok()
        {
            prune_stale(cache_root, repo, &sha).await;
        }
    }
    Ok(idx)
}

/// Keep only the just-built index per repo; older SHAs are rebuildable on
/// demand and would otherwise accumulate without bound.
async fn prune_stale(cache_root: &Path, repo: &str, keep_sha: &str) {
    let dir = cache_root.join(".inverted").join(repo);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let keep = format!("{keep_sha}.json");
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".json") && name != keep {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

async fn build_index(git_bin: &str, bare: &Path, sha: &str) -> ApiResult<InvertedIndex> {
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

    let mut blobs: Vec<(String, String)> = Vec::new(); // (oid, path)
    let mut queued_bytes = 0usize;
    let mut total_bytes = 0u64;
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
        total_bytes += size as u64;
        if size <= MAX_FILE_BYTES
            && blobs.len() < MAX_INDEX_FILES
            && queued_bytes + size <= MAX_TOTAL_BYTES
        {
            queued_bytes += size;
            blobs.push((parts[2].to_string(), path));
        }
    }

    let texts = batch_read_blobs(git_bin, bare, &blobs).await?;
    let mut idx = InvertedIndex::new(sha.to_string());
    idx.total_bytes = total_bytes;
    for ((_, path), text) in blobs.iter().zip(texts) {
        if let Some(text) = text {
            idx.add_document(path, &text);
        }
    }
    Ok(idx)
}

/// One `git cat-file --batch` pass for all blobs (same shape as the intel
/// indexer's reader; duplicated here so the search engine owns its I/O
/// contract and bounds).
async fn batch_read_blobs(
    git_bin: &str,
    bare: &Path,
    blobs: &[(String, String)],
) -> ApiResult<Vec<Option<String>>> {
    if blobs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new(git_bin);
    cmd.args(["--git-dir", &bare.to_string_lossy(), "cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot spawn git cat-file: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");

    let mut input = String::with_capacity(blobs.len() * 42);
    for (oid, _) in blobs {
        input.push_str(oid);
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

    let mut results = Vec::with_capacity(blobs.len());
    let mut pos = 0usize;
    for _ in blobs {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_index() -> InvertedIndex {
        let mut idx = InvertedIndex::new("deadbeef".to_string());
        idx.add_document(
            "src/helper.rs",
            "pub fn compute_magic(x: i32) -> i32 {\n    x * 42\n}\n",
        );
        idx.add_document(
            "src/lib.rs",
            "use crate::helper::compute_magic;\nfn main() { compute_magic(1); }\n",
        );
        idx.add_document(
            "src/other.rs",
            "pub fn unrelated() {}\n// nothing relevant here at all\n",
        );
        idx.finish();
        idx
    }

    #[test]
    fn tokenize_views() {
        let toks: HashSet<String> = tokenize("computeMagicNumber compute_magic HTTPRequest")
            .into_iter()
            .collect();
        for want in [
            "computemagicnumber",
            "compute_magic",
            "httprequest",
            "compute",
            "magic",
            "number",
            "http",
            "request",
        ] {
            assert!(toks.contains(want), "missing token view {want}");
        }
    }

    #[test]
    fn and_semantics_and_bm25_ranking() {
        let idx = sample_index();
        let hits = idx.search_bm25(&["compute_magic".to_string(), "compute".to_string()]);
        let paths: Vec<&str> = hits
            .iter()
            .map(|(d, _)| idx.docs[*d].path.as_str())
            .collect();
        assert_eq!(paths.len(), 2, "AND query must exclude unrelated doc");
        assert!(paths.contains(&"src/helper.rs"));
        assert!(paths.contains(&"src/lib.rs"));
        // Rare term beats common structure: every hit scores > 0 and the
        // definition (denser tf) is not ranked below a zero score.
        assert!(hits.iter().all(|(_, s)| *s > 0.0));
        // A term absent from the corpus yields no candidates, not a partial hit.
        assert!(idx
            .search_bm25(&["compute_magic".to_string(), "zzqqx".to_string()])
            .is_empty());
    }

    #[test]
    fn search_json_shape_and_lines() {
        let idx = sample_index();
        let v = idx.search_json("compute_magic", None);
        assert_eq!(v["engine"], "inverted-index-bm25");
        assert_eq!(v["indexed_files"], 3);
        assert!(v["total"].as_u64().unwrap() >= 3);
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        let helper = results
            .iter()
            .find(|r| r["path"] == "src/helper.rs")
            .expect("helper doc present");
        assert!(helper["matches"][0]["line"] == 1);
        assert!(helper["matches"][0]["text"]
            .as_str()
            .unwrap()
            .contains("compute_magic"));
        assert!(helper["score"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn path_filter_applies() {
        let idx = sample_index();
        let v = idx.search_json("compute_magic", Some("src/helper"));
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["path"], "src/helper.rs");
    }

    #[test]
    fn disk_roundtrip() {
        let idx = sample_index();
        let enc = serde_json::to_vec(&idx).unwrap();
        let back: InvertedIndex = serde_json::from_slice(&enc).unwrap();
        assert_eq!(back.commit, idx.commit);
        assert_eq!(back.postings.len(), idx.postings.len());
        assert_eq!(back.search_bm25(&["compute".to_string()]).len(), 2);
    }
}
