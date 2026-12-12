//! Git operations via the system `git` binary.
//!
//! - Smart/dumb HTTP is delegated to the official `git http-backend` CGI on
//!   the materialized bare repo (protocol v0 and v2, sideband, thin packs on
//!   push — all handled by git itself, nothing reimplemented).
//! - Browsing (tree/blob/log/commit/refs) uses plumbing commands
//!   (`ls-tree`, `cat-file`, `log`, `for-each-ref`, `diff-tree`).
//! - Web upload/import/gc operate on the bare repo under the repo lock and
//!   are synced back to ostore by the caller.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::io::ReaderStream;

use crate::error::{ApiError, ApiResult};

pub fn rand_suffix() -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{:x}", std::process::id(), n)
}

// ---------------------------------------------------------------- validation

pub fn valid_repo_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 100 {
        return false;
    }
    let first = name.chars().next().unwrap();
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if name.contains("..") || name.ends_with(".git") || name.ends_with('.') {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return false;
    }
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "api" | "healthz" | "assets" | "favicon.ico"
    )
}

/// Branch / rev input accepted from clients. Deliberately stricter than git:
/// no spaces/control, no `..`, no leading `-`/`/`/`.` (flag injection), no
/// trailing `/` or `.lock`, no `~^:?*[\` metacharacters.
pub fn valid_refname(s: &str) -> bool {
    if s.is_empty() || s.len() > 200 {
        return false;
    }
    if s.starts_with('-') || s.starts_with('/') || s.starts_with('.') {
        return false;
    }
    if s.ends_with('/') || s.ends_with(".lock") || s.contains("..") || s.contains("//") {
        return false;
    }
    s.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '_' | '-' | '/')
    })
}

pub fn normalize_rel_path(p: &str) -> ApiResult<String> {
    let p = p.trim().trim_matches('/');
    if p.is_empty() {
        return Ok(String::new());
    }
    if p.contains('\\') || p.contains('\0') || p.contains(':') {
        return Err(ApiError::bad_path(format!("invalid path: {p:?}")));
    }
    for seg in p.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('-') {
            return Err(ApiError::bad_path(format!("invalid path segment in: {p:?}")));
        }
        if seg.chars().any(|c| c.is_control()) {
            return Err(ApiError::bad_path(format!("invalid path: {p:?}")));
        }
    }
    Ok(p.to_string())
}

pub fn valid_upload_basename(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    if base.is_empty()
        || base == "."
        || base == ".."
        || base.starts_with('-')
        || base.chars().any(|c| c.is_control() || c == '\0')
    {
        None
    } else {
        Some(base.to_string())
    }
}

// ------------------------------------------------------------------- exec

pub struct ExecOut {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub truncated: bool,
}

pub async fn exec_raw(
    git_bin: &str,
    args: &[String],
    cap: usize,
    timeout_secs: u64,
) -> ApiResult<ExecOut> {
    exec(git_bin, args, cap, timeout_secs).await
}

async fn exec(
    git_bin: &str,
    args: &[String],
    cap: usize,
    timeout_secs: u64,
) -> ApiResult<ExecOut> {
    let mut cmd = Command::new(git_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot run {git_bin}: {e}")))?;
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 8192];
        loop {
            match err_pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 65536 {
                        buf.extend_from_slice(&chunk[..n.min(65536 - buf.len())]);
                    }
                }
            }
        }
        buf
    });
    let wait_fut = async move {
        let mut buf = Vec::new();
        let mut truncated = false;
        let mut chunk = vec![0u8; 65536];
        loop {
            match out_pipe.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > cap {
                        let keep = cap.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..keep]);
                        truncated = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        (buf, truncated)
    };
    let (out, truncated) = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        wait_fut,
    )
    .await
    {
        Ok(v) => v,
        Err(_) => {
            let _ = child.kill().await;
            return Err(ApiError::internal("git command timed out"));
        }
    };
    if truncated {
        let _ = child.kill().await;
    }
    let status = child.wait().await.ok();
    let err_bytes = err_task.await.unwrap_or_default();
    Ok(ExecOut {
        success: status.map(|s| s.success()).unwrap_or(false) && !truncated,
        stdout: out,
        stderr: String::from_utf8_lossy(&err_bytes).to_string(),
        truncated,
    })
}

async fn git_ok(git_bin: &str, args: &[String]) -> ApiResult<Vec<u8>> {
    let out = exec(git_bin, args, 64 * 1024 * 1024, 600).await?;
    if out.success {
        Ok(out.stdout)
    } else {
        Err(ApiError::internal(format!(
            "git {} failed: {}",
            args.join(" "),
            out.stderr.trim().chars().take(400).collect::<String>()
        )))
    }
}

fn bare_args(bare: &Path, extra: &[&str]) -> Vec<String> {
    let mut v = vec![
        "--git-dir".to_string(),
        bare.to_string_lossy().to_string(),
    ];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

pub async fn resolve_commit(git_bin: &str, bare: &Path, rev: &str) -> ApiResult<String> {
    if !valid_refname(rev) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid ref: {rev}")));
    }
    let spec = format!("{rev}^{{commit}}");
    let out = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &spec]),
        4096,
        30,
    )
    .await?;
    if out.success {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(ApiError::not_found(&format!("ref {rev}")))
    }
}

// ------------------------------------------------------------------ browse

pub async fn tree_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    path: &str,
) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let path = normalize_rel_path(path)?;
    // `<sha>:<path>` lists the children of that tree; bare `<sha>` lists
    // the root. (A pathspec would list the named tree itself instead.)
    let tree_spec = if path.is_empty() {
        sha.clone()
    } else {
        format!("{sha}:{path}")
    };
    let args = bare_args(bare, &["ls-tree", "-l", "-z", &tree_spec]);
    let out = exec(git_bin, &args, 16 * 1024 * 1024, 60).await?;
    if !out.success && !out.truncated {
        return Err(ApiError::internal(format!(
            "ls-tree failed: {}",
            out.stderr.trim()
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut entries = Vec::new();
    for rec in text.split('\0') {
        if rec.is_empty() {
            continue;
        }
        let Some((meta, name)) = rec.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let (mode, typ, oid, size) = (parts[0], parts[1], parts[2], parts[3]);
        let full_name = name.to_string();
        let display = full_name.rsplit('/').next().unwrap_or(&full_name).to_string();
        let entry_path = if path.is_empty() {
            full_name.clone()
        } else {
            format!("{path}/{display}")
        };
        entries.push(json!({
            "name": display,
            "path": entry_path,
            "type": typ,
            "mode": mode,
            "oid": oid,
            "size": size.parse::<u64>().ok(),
        }));
    }
    Ok(json!({
        "ref": rev,
        "commit": sha,
        "path": path,
        "entries": entries,
        "truncated": out.truncated,
    }))
}

pub async fn blob_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    path: &str,
) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let path = normalize_rel_path(path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path must name a file"));
    }
    let spec = format!("{sha}:{path}");
    let typ_out = exec(
        git_bin,
        &bare_args(bare, &["cat-file", "-t", &spec]),
        1024,
        30,
    )
    .await?;
    let typ = String::from_utf8_lossy(&typ_out.stdout).trim().to_string();
    if !typ_out.success {
        return Err(ApiError::not_found(&path));
    }
    if typ != "blob" {
        return Err(ApiError::bad_request(
            "NOT_A_FILE",
            format!("{path} is a {typ}, not a file"),
        ));
    }
    let oid_out = git_ok(git_bin, &bare_args(bare, &["rev-parse", &spec])).await?;
    let oid = String::from_utf8_lossy(&oid_out).trim().to_string();
    let size_out = git_ok(git_bin, &bare_args(bare, &["cat-file", "-s", &spec])).await?;
    let size: u64 = String::from_utf8_lossy(&size_out)
        .trim()
        .parse()
        .unwrap_or(0);
    const CAP: usize = 4 * 1024 * 1024;
    let out = exec(git_bin, &bare_args(bare, &["show", &spec]), CAP, 60).await?;
    let head_nul = out.stdout.iter().take(8192).any(|b| *b == 0);
    let binary = head_nul || std::str::from_utf8(&out.stdout).is_err();
    Ok(json!({
        "ref": rev,
        "commit": sha,
        "path": path,
        "oid": oid,
        "size": size,
        "binary": binary,
        "truncated": out.truncated,
        "content": if binary { Value::Null } else { json!(String::from_utf8_lossy(&out.stdout).to_string()) },
    }))
}

const LOG_FMT: &str = "--format=%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%aI%x1f%s%x1f%b%x1e";

fn parse_log_records(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() < 7 {
            continue;
        }
        let parents: Vec<&str> = f[2].split_whitespace().collect();
        out.push(json!({
            "sha": f[0].trim(),
            "short": f[1].trim(),
            "parents": parents,
            "author": f[3],
            "email": f[4],
            "date": f[5],
            "subject": f[6],
            "body": f.get(7).copied().unwrap_or("").trim_end(),
        }));
    }
    out
}

pub async fn log_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    path: Option<&str>,
    q: Option<&str>,
    author: Option<&str>,
    limit: usize,
    skip: usize,
) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let limit = limit.clamp(1, 200);
    let fetch_n = limit + 1;
    let mut args = bare_args(
        bare,
        &[
            "log",
            LOG_FMT,
            &format!("-n{fetch_n}"),
            &format!("--skip={skip}"),
        ],
    );
    if let Some(q) = q.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(format!("--grep={q}"));
        args.push("-i".to_string());
        args.push("--fixed-strings".to_string());
    }
    if let Some(a) = author.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(format!("--author={a}"));
    }
    args.push(sha.clone());
    if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = normalize_rel_path(p)?;
        if !clean.is_empty() {
            args.push("--".to_string());
            args.push(clean);
        }
    }
    let out = exec(git_bin, &args, 16 * 1024 * 1024, 60).await?;
    if !out.success && !out.truncated {
        return Err(ApiError::internal(format!(
            "git log failed: {}",
            out.stderr.trim()
        )));
    }
    let mut commits = parse_log_records(&String::from_utf8_lossy(&out.stdout));
    let has_more = commits.len() > limit;
    commits.truncate(limit);
    Ok(json!({
        "ref": rev,
        "commit": sha,
        "commits": commits,
        "limit": limit,
        "skip": skip,
        "has_more": has_more,
    }))
}

async fn diff_files_json(git_bin: &str, bare: &Path, extra_args: &[&str]) -> ApiResult<Vec<Value>> {
    let mut ns_args = vec!["diff-tree", "--no-commit-id", "-r", "-M", "--name-status", "-z"];
    let mut num_args = vec!["diff-tree", "--no-commit-id", "-r", "-M", "--numstat", "-z"];
    if extra_args.first() == Some(&"__DIFF__") {
        ns_args = vec!["diff", "-M", "--name-status", "-z"];
        num_args = vec!["diff", "-M", "--numstat", "-z"];
        ns_args.extend_from_slice(&extra_args[1..]);
        num_args.extend_from_slice(&extra_args[1..]);
    } else {
        ns_args.extend_from_slice(extra_args);
        num_args.extend_from_slice(extra_args);
    }
    let ns_out = exec(git_bin, &bare_args(bare, &ns_args), 4 * 1024 * 1024, 60).await?;
    let num_out = exec(git_bin, &bare_args(bare, &num_args), 4 * 1024 * 1024, 60).await?;

    // Parse --name-status -z
    let mut status_list: Vec<(String, String, Option<String>)> = Vec::new();
    let toks: Vec<&[u8]> = ns_out.stdout.split(|b| *b == 0).collect();
    let mut i = 0;
    while i < toks.len() {
        let code = String::from_utf8_lossy(toks[i]).to_string();
        if code.is_empty() {
            i += 1;
            continue;
        }
        let first = code.chars().next().unwrap_or('M').to_string();
        if (first == "R" || first == "C") && i + 2 < toks.len() {
            let old_p = String::from_utf8_lossy(toks[i + 1]).to_string();
            let new_p = String::from_utf8_lossy(toks[i + 2]).to_string();
            status_list.push((first, new_p, Some(old_p)));
            i += 3;
        } else if i + 1 < toks.len() {
            let p = String::from_utf8_lossy(toks[i + 1]).to_string();
            status_list.push((first, p, None));
            i += 2;
        } else {
            break;
        }
    }

    // Parse --numstat -z: "<add>\t<del>\t<path>\0" or for rename "<add>\t<del>\t\0<old>\0<new>\0"
    let mut num_map: std::collections::HashMap<String, (Option<u64>, Option<u64>, bool)> =
        std::collections::HashMap::new();
    let ntoks: Vec<&[u8]> = num_out.stdout.split(|b| *b == 0).collect();
    let mut j = 0;
    while j < ntoks.len() {
        let rec = String::from_utf8_lossy(ntoks[j]);
        if rec.is_empty() {
            j += 1;
            continue;
        }
        let parts: Vec<&str> = rec.splitn(3, '\t').collect();
        if parts.len() == 3 {
            let binary = parts[0] == "-" || parts[1] == "-";
            let add = if binary { None } else { parts[0].parse::<u64>().ok() };
            let del = if binary { None } else { parts[1].parse::<u64>().ok() };
            if parts[2].is_empty() && j + 2 < ntoks.len() {
                let new_p = String::from_utf8_lossy(ntoks[j + 2]).to_string();
                num_map.insert(new_p, (add, del, binary));
                j += 3;
            } else {
                num_map.insert(parts[2].to_string(), (add, del, binary));
                j += 1;
            }
        } else {
            j += 1;
        }
    }

    let mut out = Vec::with_capacity(status_list.len());
    for (status, path, old_path) in status_list {
        let (add, del, binary) = num_map.get(&path).copied().unwrap_or((Some(0), Some(0), false));
        out.push(json!({
            "path": path,
            "old_path": old_path,
            "status": status,
            "additions": add,
            "deletions": del,
            "binary": binary,
        }));
    }
    Ok(out)
}

pub async fn commit_json(git_bin: &str, bare: &Path, sha_in: &str) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, sha_in).await?;
    let meta_out = git_ok(
        git_bin,
        &bare_args(
            bare,
            &[
                "show",
                "-s",
                "--format=%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%aI%x1f%s%x1f%b",
                &sha,
            ],
        ),
    )
    .await?;
    let meta_text = String::from_utf8_lossy(&meta_out).trim().to_string();
    let f: Vec<&str> = meta_text.split('\x1f').collect();
    let get = |i: usize| f.get(i).copied().unwrap_or("").to_string();
    let files = diff_files_json(git_bin, bare, &["--root", "-m", "--first-parent", &sha]).await?;
    let stat_out = exec(
        git_bin,
        &bare_args(bare, &["diff-tree", "--no-commit-id", "--root", "-m", "--first-parent", "-r", "--stat", &sha]),
        256 * 1024,
        60,
    )
    .await?;
    let patch_out = exec(
        git_bin,
        &bare_args(bare, &["diff-tree", "--no-commit-id", "--root", "-m", "--first-parent", "-r", "-p", &sha]),
        1024 * 1024,
        60,
    )
    .await?;
    Ok(json!({
        "sha": get(0),
        "short": get(1),
        "parents": get(2).split_whitespace().collect::<Vec<_>>(),
        "author": get(3),
        "email": get(4),
        "date": get(5),
        "subject": get(6),
        "body": get(7).trim_end().to_string(),
        "files": files,
        "stat": String::from_utf8_lossy(&stat_out.stdout).to_string(),
        "stat_truncated": stat_out.truncated,
        "patch": String::from_utf8_lossy(&patch_out.stdout).to_string(),
        "patch_truncated": patch_out.truncated,
    }))
}

pub async fn refs_json(git_bin: &str, bare: &Path) -> ApiResult<Value> {
    let head_out = exec(
        git_bin,
        &bare_args(bare, &["symbolic-ref", "--short", "-q", "HEAD"]),
        1024,
        30,
    )
    .await?;
    let mut default_branch =
        String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    let b_out = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)%1f%(objectname)%1f%(objectname:short)%1f%(committerdate:iso8601)%1f%(authorname)%1f%(subject)%1e",
                "refs/heads/",
            ],
        ),
        4 * 1024 * 1024,
        30,
    )
    .await?;

    let mut raw_branches: Vec<(String, String, String, String, String, String)> = Vec::new();
    for rec in String::from_utf8_lossy(&b_out.stdout).split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() >= 6 {
            raw_branches.push((
                f[0].to_string(),
                f[1].to_string(),
                f[2].to_string(),
                f[3].to_string(),
                f[4].to_string(),
                f[5].to_string(),
            ));
        }
    }

    if default_branch.is_empty() {
        if let Some(first) = raw_branches.first() {
            default_branch = first.0.clone();
        } else {
            default_branch = "main".to_string();
        }
    }

    let default_sha = raw_branches
        .iter()
        .find(|b| b.0 == default_branch)
        .map(|b| b.1.clone());

    let mut branches = Vec::with_capacity(raw_branches.len());
    for (idx, (name, sha, short, date, author, subject)) in raw_branches.into_iter().enumerate() {
        let is_default = name == default_branch;
        let (ahead, behind) = if is_default {
            (Some(0u64), Some(0u64))
        } else if idx < 100 {
            if let Some(ref dsha) = default_sha {
                let ab = exec(
                    git_bin,
                    &bare_args(bare, &["rev-list", "--left-right", "--count", &format!("{dsha}...{sha}")]),
                    1024,
                    15,
                )
                .await?;
                if ab.success {
                    let s = String::from_utf8_lossy(&ab.stdout);
                    let mut it = s.split_whitespace();
                    let beh = it.next().and_then(|x| x.parse::<u64>().ok());
                    let ahd = it.next().and_then(|x| x.parse::<u64>().ok());
                    (ahd, beh)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        branches.push(json!({
            "name": name,
            "sha": sha,
            "short": short,
            "date": date,
            "author": author,
            "subject": subject,
            "ahead": ahead,
            "behind": behind,
            "is_default": is_default,
        }));
    }

    let mut tags = Vec::new();
    let t_out = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "for-each-ref",
                "--sort=-creatordate",
                "--format=%(refname:short)%1f%(objecttype)%1f%(objectname)%1f%(*objectname)%1f%(objectname:short)%1f%(*objectname:short)%1f%(creatordate:iso8601)%1f%(contents:subject)%1f%(contents)%1e",
                "refs/tags/",
            ],
        ),
        4 * 1024 * 1024,
        30,
    )
    .await?;
    for rec in String::from_utf8_lossy(&t_out.stdout).split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() >= 8 {
            let annotated = f[1] == "tag";
            let sha = if annotated && !f[3].is_empty() { f[3] } else { f[2] };
            let short = if annotated && !f[5].is_empty() { f[5] } else { f[4] };
            let msg = if annotated {
                f.get(8).copied().unwrap_or("").trim().to_string()
            } else {
                String::new()
            };
            tags.push(json!({
                "name": f[0],
                "sha": sha,
                "short": short,
                "date": f[6],
                "subject": f[7],
                "annotated": annotated,
                "message": msg,
            }));
        }
    }

    let mut head_commit = Value::Null;
    if let Ok(sha) = resolve_commit(git_bin, bare, "HEAD").await {
        let log_out = exec(
            git_bin,
            &bare_args(bare, &["log", "-1", LOG_FMT, &sha]),
            65536,
            30,
        )
        .await?;
        let recs = parse_log_records(&String::from_utf8_lossy(&log_out.stdout));
        if let Some(first) = recs.into_iter().next() {
            head_commit = first;
        }
    }
    Ok(json!({
        "default_branch": default_branch,
        "branches": branches,
        "tags": tags,
        "head_commit": head_commit,
    }))
}

/// Stream a blob: returns (body, size).
pub async fn raw_stream(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    path: &str,
) -> ApiResult<(axum::body::Body, u64)> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let path = normalize_rel_path(path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path must name a file"));
    }
    let spec = format!("{sha}:{path}");
    let size_out = git_ok(git_bin, &bare_args(bare, &["cat-file", "-s", &spec])).await?;
    let size: u64 = String::from_utf8_lossy(&size_out)
        .trim()
        .parse()
        .unwrap_or(0);
    let mut child = Command::new(git_bin)
        .args(bare_args(bare, &["cat-file", "blob", &spec]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let stdout = child.stdout.take().expect("piped");
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok((axum::body::Body::from_stream(ReaderStream::new(stdout)), size))
}

// ------------------------------------------------------------- maintenance

pub async fn create_bare(git_bin: &str, bare: &Path, initial_branch: &str) -> ApiResult<()> {
    if let Some(parent) = bare.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let args = vec![
        "init".to_string(),
        "--bare".to_string(),
        format!("--initial-branch={initial_branch}"),
        bare.to_string_lossy().to_string(),
    ];
    git_ok(git_bin, &args).await?;
    Ok(())
}

/// Guard rail: a shallow client cannot reach a ref that receive-pack would
/// reject anyway; refusing the whole push only wastes the client's upload.
/// Reading the current value first keeps this idempotent and cheaper than an
/// unconditional `git config` write on every push.
async fn config_get(git_bin: &str, bare: &Path, key: &str) -> Option<String> {
    let out = exec(git_bin, &bare_args(bare, &["config", "--get", key]), 4096, 10)
        .await
        .ok()?;
    if !out.success {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Ensure the server-side receive policy for `bare`. Called for every push so
/// pre-existing repos pick the policy up without a migration.
pub async fn ensure_receive_config(
    git_bin: &str,
    bare: &Path,
    accept_shallow: bool,
    deny_non_ff: bool,
) -> ApiResult<()> {
    let want_shallow = if accept_shallow { "true" } else { "false" };
    if config_get(git_bin, bare, "receive.shallowupdate").await.as_deref() != Some(want_shallow) {
        git_ok(
            git_bin,
            &bare_args(bare, &["config", "receive.shallowupdate", want_shallow]),
        )
        .await?;
    }
    let want_ff = if deny_non_ff { "true" } else { "false" };
    if config_get(git_bin, bare, "receive.denyNonFastForwards")
        .await
        .as_deref()
        != Some(want_ff)
    {
        git_ok(
            git_bin,
            &bare_args(bare, &["config", "receive.denyNonFastForwards", want_ff]),
        )
        .await?;
    }
    Ok(())
}

pub async fn gc_bare(git_bin: &str, bare: &Path) -> ApiResult<()> {
    let out = exec(
        git_bin,
        &bare_args(bare, &["gc", "--prune=now", "--quiet"]),
        1024 * 1024,
        600,
    )
    .await?;
    if out.success || out.truncated {
        let _ = out;
        Ok(())
    } else {
        Err(ApiError::internal(format!(
            "git gc failed: {}",
            out.stderr.trim()
        )))
    }
}

/// Ensure HEAD points at a real branch after import/clone oddities.
pub async fn ensure_head(git_bin: &str, bare: &Path) -> ApiResult<()> {
    if resolve_commit(git_bin, bare, "HEAD").await.is_ok() {
        return Ok(());
    }
    let out = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--count=1",
                "refs/heads/",
            ],
        ),
        4096,
        30,
    )
    .await?;
    let first = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !first.is_empty() {
        git_ok(git_bin, &bare_args(bare, &["symbolic-ref", "HEAD", &first])).await?;
    }
    Ok(())
}

pub async fn import_clone(git_bin: &str, url: &str, bare: &Path) -> ApiResult<()> {
    if let Some(parent) = bare.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut cmd = Command::new(git_bin);
    cmd.args(["clone", "--mirror", "--quiet", url])
        .arg(bare.as_os_str())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = cmd.output().await;
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(ApiError::bad_request(
            "IMPORT_FAILED",
            format!(
                "git clone --mirror failed: {}",
                String::from_utf8_lossy(&o.stderr).trim().chars().take(400).collect::<String>()
            ),
        )),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

// ------------------------------------------------------------ web upload

pub struct CommitFilesOpts {
    pub branch: String,
    pub target_path: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub removals: Vec<String>,
    /// (absolute temp file, basename to place under target_path)
    pub incoming: Vec<(PathBuf, String)>,
}

/// Clone the bare repo to a temp worktree, apply uploads/removals, commit,
/// and push back into the bare repo (local receive-pack). Returns new sha.
pub async fn commit_files(
    git_bin: &str,
    cache_root: &Path,
    bare: &Path,
    default_branch: &str,
    opts: &CommitFilesOpts,
) -> ApiResult<String> {
    let work_root = cache_root.join(".work").join(rand_suffix());
    tokio::fs::create_dir_all(&work_root).await?;
    let result = commit_files_inner(git_bin, &work_root, bare, default_branch, opts).await;
    if work_root.exists() {
        let _ = tokio::fs::remove_dir_all(&work_root).await;
    }
    result
}

async fn commit_files_inner(
    git_bin: &str,
    work: &Path,
    bare: &Path,
    default_branch: &str,
    opts: &CommitFilesOpts,
) -> ApiResult<String> {
    let branch = if opts.branch.is_empty() {
        default_branch.to_string()
    } else {
        opts.branch.clone()
    };
    if !valid_refname(&branch) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {branch}")));
    }
    let target = normalize_rel_path(&opts.target_path)?;
    validate_author(&opts.author_name, &opts.author_email)?;
    let message = opts.message.trim();
    if message.is_empty() {
        return Err(ApiError::bad_request("INVALID_MESSAGE", "commit message must not be empty"));
    }
    if message.len() > 10_000 {
        return Err(ApiError::bad_request("INVALID_MESSAGE", "commit message too long"));
    }
    // Clone (no hardlinks: pack files must never be shared with the bare repo).
    let clone_args = vec![
        "clone".to_string(),
        "--no-hardlinks".to_string(),
        "--quiet".to_string(),
        bare.to_string_lossy().to_string(),
        work.to_string_lossy().to_string(),
    ];
    git_ok(git_bin, &clone_args).await?;
    let work_args = |extra: &[&str]| -> Vec<String> {
        let mut v = vec!["-C".to_string(), work.to_string_lossy().to_string()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    git_ok(git_bin, &work_args(&["config", "user.name", &opts.author_name])).await?;
    git_ok(git_bin, &work_args(&["config", "user.email", &opts.author_email])).await?;
    // Branch handling: switch to existing branch or create from current HEAD.
    let switch = exec(
        git_bin,
        &work_args(&["checkout", "--quiet", &branch]),
        4096,
        60,
    )
    .await?;
    if !switch.success {
        git_ok(git_bin, &work_args(&["checkout", "--quiet", "-b", &branch])).await?;
    }
    // Removals first.
    for rel in &opts.removals {
        let rel = normalize_rel_path(rel)?;
        if rel.is_empty() {
            continue;
        }
        let _ = exec(
            git_bin,
            &work_args(&["rm", "-r", "--quiet", "--ignore-unmatch", "--", &rel]),
            65536,
            60,
        )
        .await?;
    }
    // Uploads.
    for (src, base) in &opts.incoming {
        let dest_rel = if target.is_empty() {
            base.clone()
        } else {
            format!("{target}/{base}")
        };
        let dest = work.join(&dest_rel);
        if let Some(p) = dest.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        tokio::fs::copy(src, &dest).await?;
    }
    git_ok(git_bin, &work_args(&["add", "-A"])).await?;
    let status = git_ok(git_bin, &work_args(&["status", "--porcelain"])).await?;
    if status.is_empty() {
        return Err(ApiError::conflict("NO_CHANGES", "nothing to commit: no file changes detected"));
    }
    git_ok(git_bin, &work_args(&["commit", "--quiet", "-m", message])).await?;
    let sha_out = git_ok(git_bin, &work_args(&["rev-parse", "HEAD"])).await?;
    let sha = String::from_utf8_lossy(&sha_out).trim().to_string();
    git_ok(git_bin, &work_args(&["push", "--quiet", "origin", &branch])).await?;
    Ok(sha)
}

// --------------------------------------------------------- http-backend

pub struct CgiOut {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub file: PathBuf,
    pub offset: u64,
}

fn parse_cgi_head(head: &[u8]) -> (u16, Vec<(String, String)>, u64) {
    let find = |needle: &[u8]| -> Option<usize> {
        head.windows(needle.len()).position(|w| w == needle)
    };
    let (text_end, offset) = match (find(b"\r\n\r\n"), find(b"\n\n")) {
        (Some(a), Some(b)) => {
            if a < b {
                (a, (a + 4) as u64)
            } else {
                (b, (b + 2) as u64)
            }
        }
        (Some(a), None) => (a, (a + 4) as u64),
        (None, Some(b)) => (b, (b + 2) as u64),
        (None, None) => (head.len(), 0),
    };
    let text = String::from_utf8_lossy(&head[..text_end]);
    let mut status = 200u16;
    let mut headers = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("status:") {
            // rest is lowercased value; parse leading number from original.
            let orig = line.split(':').nth(1).unwrap_or("");
            let _ = rest;
            if let Some(n) = orig
                .trim()
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u16>().ok())
            {
                status = n;
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (status, headers, offset)
}

/// Run `git http-backend` for one request against the materialized repo.
/// Request body streams into the child; CGI output streams to a temp file
/// (deleted after a grace period; swept at startup when stale).
#[allow(clippy::too_many_arguments)]
pub async fn http_backend(
    git_bin: &str,
    cache_root: &Path,
    name: &str,
    rest: &str,
    method: &str,
    query_raw: &str,
    content_type: Option<&str>,
    git_protocol: Option<String>,
    remote_user: Option<&str>,
    body: axum::body::Body,
) -> ApiResult<CgiOut> {
    let tmp_dir = cache_root.join(".cgi-tmp");
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let out_path = tmp_dir.join(format!("{}.out", rand_suffix()));
    let out_file = std::fs::File::create(&out_path)?;
    let path_info = format!("/{name}.git{rest}");
    let mut cmd = Command::new(git_bin);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", cache_root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", &path_info)
        .env("REQUEST_METHOD", method)
        .env("QUERY_STRING", query_raw)
        .env("CONTENT_TYPE", content_type.unwrap_or(""))
        .env("REMOTE_ADDR", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(u) = remote_user {
        cmd.env("REMOTE_USER", u);
    }
    if let Some(p) = &git_protocol {
        cmd.env("GIT_PROTOCOL", p);
        cmd.env("HTTP_GIT_PROTOCOL", p);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot run git http-backend: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let copy_task = tokio::spawn(async move {
        let mut reader = tokio_util::io::StreamReader::new(
            futures::StreamExt::map(
                body.into_data_stream(),
                |r| r.map_err(|e| std::io::Error::other(e.to_string())),
            ),
        );
        let _ = tokio::io::copy(&mut reader, &mut stdin).await;
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 8192];
        loop {
            match stderr_pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 65536 {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
        buf
    });
    let waited = tokio::time::timeout(std::time::Duration::from_secs(3600), child.wait()).await;
    let _ = copy_task.await;
    let err_bytes = err_task.await.unwrap_or_default();
    match waited {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            return Err(ApiError::internal(format!("git http-backend error: {e}")));
        }
        Err(_) => {
            return Err(ApiError::internal("git http-backend timed out"));
        }
    }
    // Parse CGI header, then stream the body file to the caller.
    let mut head_buf = vec![0u8; 65536];
    let nread = {
        use std::io::Read;
        let mut f = std::fs::File::open(&out_path)?;
        f.read(&mut head_buf).unwrap_or(0)
    };
    head_buf.truncate(nread);
    let (status, headers, offset) = parse_cgi_head(&head_buf);
    if status >= 400 {
        tracing::warn!(
            repo = %name,
            path = %path_info,
            status,
            stderr = %String::from_utf8_lossy(&err_bytes).chars().take(500).collect::<String>(),
            "git http-backend error response"
        );
    }
    // Deferred cleanup: response body streams this file; remove it later.
    // Startup sweep removes anything older than an hour regardless.
    let cleanup_path = out_path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        let _ = tokio::fs::remove_file(&cleanup_path).await;
    });
    Ok(CgiOut {
        status,
        headers,
        file: out_path,
        offset,
    })
}

pub async fn sweep_cgi_tmp(cache_root: &Path) {
    let dir = cache_root.join(".cgi-tmp");
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            if let Ok(m) = entry.metadata().await {
                if let Ok(modified) = m.modified() {
                    if modified
                        .elapsed()
                        .map(|d| d.as_secs() > 3600)
                        .unwrap_or(true)
                    {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
        }
    }
    let work = cache_root.join(".work");
    if work.exists() {
        let _ = tokio::fs::remove_dir_all(&work).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgi_head_parsing() {
        let raw = b"Status: 403 Forbidden\r\nContent-Type: text/plain\r\n\r\nbody-bytes";
        let (status, headers, offset) = parse_cgi_head(raw);
        assert_eq!(status, 403);
        assert_eq!(offset as usize, raw.len() - b"body-bytes".len());
        assert!(headers.iter().any(|(k, v)| k == "Content-Type" && v == "text/plain"));
        assert_eq!(&raw[offset as usize..], b"body-bytes");
    }

    #[test]
    fn validation_rules() {
        assert!(valid_repo_name("hello-world_1"));
        assert!(!valid_repo_name("../x"));
        assert!(!valid_repo_name("a.git"));
        assert!(!valid_repo_name("-x"));
        assert!(!valid_repo_name("api"));
        assert!(valid_refname("feature/foo-1.2"));
        assert!(!valid_refname("-rf"));
        assert!(!valid_refname("a/../b"));
        assert!(!valid_refname("a b"));
        assert_eq!(normalize_rel_path("a/b.txt").unwrap(), "a/b.txt");
        assert!(normalize_rel_path("../etc").is_err());
        assert!(normalize_rel_path("a:b").is_err());
        assert_eq!(valid_upload_basename("dir\\win.txt").unwrap(), "win.txt");
    }
}

/// Reject author identities that could be parsed as git command-line options
/// or corrupt commit headers (values are passed as argv, never via shell,
/// but a leading '-' or embedded '<' '>' / newlines are still refused).
fn validate_author(name: &str, email: &str) -> ApiResult<()> {
    let name = name.trim();
    let email = email.trim();
    let bad = |what: &str| ApiError::bad_request("INVALID_AUTHOR", format!("invalid author {what}"));
    if name.is_empty() || name.len() > 100 || name.starts_with('-') {
        return Err(bad("name"));
    }
    if name.chars().any(|c| c.is_control() || c == '<' || c == '>') {
        return Err(bad("name"));
    }
    if email.len() > 254 || email.starts_with('-') || email.matches('@').count() != 1 {
        return Err(bad("email"));
    }
    let (local, domain) = email.split_once('@').unwrap();
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        return Err(bad("email"));
    }
    if email.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | ';' | ',' | '"' | '\'')) {
        return Err(bad("email"));
    }
    Ok(())
}

/// Streaming variant of `http_backend` for read-only operations
/// (upload-pack / dumb GET): CGI headers are parsed as soon as
/// http-backend emits them and the body streams straight to the client.
/// Nothing is spooled, so a large clone's first byte arrives immediately
/// instead of after the whole pack is generated — important behind
/// proxies/tunnels with header/idle timeouts. Pushes keep the buffered
/// variant so sync-back-to-ostore completes before the response.
#[allow(clippy::too_many_arguments)]
pub async fn http_backend_stream(
    git_bin: &str,
    cache_root: &Path,
    name: &str,
    rest: &str,
    method: &str,
    query_raw: &str,
    content_type: Option<&str>,
    git_protocol: Option<String>,
    remote_user: Option<&str>,
    body: axum::body::Body,
) -> ApiResult<(u16, Vec<(String, String)>, axum::body::Body)> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let path_info = format!("/{name}.git{rest}");
    let mut cmd = Command::new(git_bin);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", cache_root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", &path_info)
        .env("REQUEST_METHOD", method)
        .env("QUERY_STRING", query_raw)
        .env("CONTENT_TYPE", content_type.unwrap_or(""))
        .env("REMOTE_ADDR", "127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(u) = remote_user {
        cmd.env("REMOTE_USER", u);
    }
    if let Some(p) = &git_protocol {
        cmd.env("GIT_PROTOCOL", p);
        cmd.env("HTTP_GIT_PROTOCOL", p);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot run git http-backend: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let repo_name = name.to_string();
    let repo_path_info = path_info.clone();
    tokio::spawn(async move {
        let mut reader = tokio_util::io::StreamReader::new(
            futures::StreamExt::map(
                body.into_data_stream(),
                |r| r.map_err(|e| std::io::Error::other(e.to_string())),
            ),
        );
        let _ = tokio::io::copy(&mut reader, &mut stdin).await;
    });
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 8192];
        loop {
            match stderr_pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 65536 {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
        let status = child.wait().await;
        if let Ok(st) = status {
            if !st.success() {
                tracing::warn!(
                    repo = %repo_name,
                    path = %repo_path_info,
                    status = %st,
                    stderr = %String::from_utf8_lossy(&buf).chars().take(400).collect::<String>(),
                    "git http-backend (stream) exited non-zero"
                );
            }
        }
    });
    let mut reader = BufReader::new(stdout_pipe);
    let mut status = 200u16;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| ApiError::internal(format!("reading CGI headers: {e}")))?;
        if n == 0 {
            break;
        }
        total += n;
        if total > 65536 {
            return Err(ApiError::internal("CGI header block too large"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("status:") {
            let _ = rest;
            if let Some(code) = trimmed
                .split(':')
                .nth(1)
                .and_then(|v| v.trim().split_whitespace().next())
                .and_then(|v| v.parse::<u16>().ok())
            {
                status = code;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((
        status,
        headers,
        axum::body::Body::from_stream(ReaderStream::new(reader)),
    ))
}

/// Cheap post-push cleanup for large repos: drop loose objects already in
/// packs without rewriting the packs themselves.
pub async fn prune_packed(git_bin: &str, bare: &Path) {
    let out = exec(
        git_bin,
        &bare_args(bare, &["prune-packed", "-q"]),
        1024 * 1024,
        300,
    )
    .await;
    if let Ok(o) = out {
        if !o.success && !o.truncated {
            tracing::warn!(stderr = %o.stderr.trim(), "git prune-packed failed (continuing)");
        }
    }
}


// ------------------------------------------------------ v0.2 read operations

async fn exec_ext(
    git_bin: &str,
    args: &[String],
    envs: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    cap: usize,
    timeout_secs: u64,
) -> ApiResult<ExecOut> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = Command::new(git_bin);
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot run {git_bin}: {e}")))?;
    if let Some(data) = stdin_bytes {
        let mut sin = child.stdin.take().expect("piped");
        let owned = data.to_vec();
        tokio::spawn(async move {
            let _ = sin.write_all(&owned).await;
            let _ = sin.shutdown().await;
        });
    }
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 8192];
        loop {
            match err_pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 65536 {
                        buf.extend_from_slice(&chunk[..n.min(65536 - buf.len())]);
                    }
                }
            }
        }
        buf
    });
    let wait_fut = async move {
        let mut buf = Vec::new();
        let mut truncated = false;
        let mut chunk = vec![0u8; 65536];
        loop {
            match out_pipe.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > cap {
                        let keep = cap.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..keep]);
                        truncated = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        (buf, truncated)
    };
    let (out, truncated) = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        wait_fut,
    )
    .await
    {
        Ok(v) => v,
        Err(_) => {
            let _ = child.kill().await;
            return Err(ApiError::internal("git command timed out"));
        }
    };
    if truncated {
        let _ = child.kill().await;
    }
    let status = child.wait().await.ok();
    let err_bytes = err_task.await.unwrap_or_default();
    Ok(ExecOut {
        success: status.map(|s| s.success()).unwrap_or(false) && !truncated,
        stdout: out,
        stderr: String::from_utf8_lossy(&err_bytes).to_string(),
        truncated,
    })
}

pub async fn blame_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    path: &str,
) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let path = normalize_rel_path(path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path required"));
    }
    let out = exec(
        git_bin,
        &bare_args(bare, &["blame", "--porcelain", &sha, "--", &path]),
        16 * 1024 * 1024,
        60,
    )
    .await?;
    if !out.success {
        return Err(ApiError::not_found(&path));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut hunks: Vec<Value> = Vec::new();
    let mut cur_sha = String::new();
    let mut cur_author = String::new();
    let mut cur_email = String::new();
    let mut cur_time: i64 = 0;
    let mut cur_summary = String::new();
    let mut last_hunk: Option<(String, usize, usize)> = None;

    for line in text.lines() {
        if line.starts_with('\t') {
            // Content line finishes this blame entry.
            if !cur_sha.is_empty() && !commits.contains_key(&cur_sha) {
                let dt = chrono::DateTime::from_timestamp(cur_time, 0)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                let short: String = cur_sha.chars().take(7).collect();
                commits.insert(
                    cur_sha.clone(),
                    json!({
                        "short": short,
                        "author": cur_author,
                        "email": cur_email,
                        "date": dt,
                        "subject": cur_summary,
                    }),
                );
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("author ") {
            cur_author = rest.to_string();
        } else if let Some(rest) = line.strip_prefix("author-mail ") {
            cur_email = rest.trim_matches(&['<', '>'][..]).to_string();
        } else if let Some(rest) = line.strip_prefix("author-time ") {
            cur_time = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("summary ") {
            cur_summary = rest.to_string();
        } else {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 && parts[0].len() == 40 && parts[0].chars().all(|c| c.is_ascii_hexdigit()) {
                let csha = parts[0].to_string();
                let final_line: usize = parts[2].parse().unwrap_or(0);
                cur_sha = csha.clone();
                if final_line > 0 {
                    match &mut last_hunk {
                        Some((prev_sha, prev_start, prev_count))
                            if *prev_sha == csha && *prev_start + *prev_count == final_line =>
                        {
                            *prev_count += 1;
                        }
                        _ => {
                            if let Some((ps, st, cnt)) = last_hunk.take() {
                                hunks.push(json!({ "sha": ps, "start": st, "count": cnt }));
                            }
                            last_hunk = Some((csha, final_line, 1));
                        }
                    }
                }
            }
        }
    }
    if let Some((ps, st, cnt)) = last_hunk {
        hunks.push(json!({ "sha": ps, "start": st, "count": cnt }));
    }

    Ok(json!({
        "commit": sha,
        "path": path,
        "hunks": hunks,
        "commits": commits,
    }))
}

pub async fn compare_json(
    git_bin: &str,
    bare: &Path,
    base: &str,
    head: &str,
) -> ApiResult<Value> {
    let base_sha = resolve_commit(git_bin, bare, base).await?;
    let head_sha = resolve_commit(git_bin, bare, head).await?;

    let mb_out = exec(
        git_bin,
        &bare_args(bare, &["merge-base", &base_sha, &head_sha]),
        1024,
        30,
    )
    .await?;
    let merge_base = if mb_out.success {
        String::from_utf8_lossy(&mb_out.stdout).trim().to_string()
    } else {
        base_sha.clone()
    };

    let ab_out = exec(
        git_bin,
        &bare_args(
            bare,
            &["rev-list", "--left-right", "--count", &format!("{base_sha}...{head_sha}")],
        ),
        1024,
        30,
    )
    .await?;
    let (behind, ahead) = if ab_out.success {
        let s = String::from_utf8_lossy(&ab_out.stdout);
        let mut it = s.split_whitespace();
        let b = it.next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let a = it.next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        (b, a)
    } else {
        (0, 0)
    };

    let log_out = exec(
        git_bin,
        &bare_args(
            bare,
            &["log", LOG_FMT, "-n250", &format!("{base_sha}..{head_sha}")],
        ),
        8 * 1024 * 1024,
        30,
    )
    .await?;
    let commits = parse_log_records(&String::from_utf8_lossy(&log_out.stdout));

    let files = diff_files_json(git_bin, bare, &["__DIFF__", &merge_base, &head_sha]).await?;
    let patch_out = exec(
        git_bin,
        &bare_args(bare, &["diff", "-M", &merge_base, &head_sha]),
        1024 * 1024,
        60,
    )
    .await?;

    let (mergeable, conflicts) = check_merge_tree(git_bin, bare, &base_sha, &head_sha).await?;

    Ok(json!({
        "base": base,
        "head": head,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "merge_base": merge_base,
        "ahead": ahead,
        "behind": behind,
        "commits": commits,
        "files": files,
        "patch": String::from_utf8_lossy(&patch_out.stdout).to_string(),
        "patch_truncated": patch_out.truncated,
        "mergeable": mergeable,
        "conflicts": conflicts,
    }))
}

async fn check_merge_tree(
    git_bin: &str,
    bare: &Path,
    base_sha: &str,
    head_sha: &str,
) -> ApiResult<(bool, Vec<String>)> {
    let mt = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                base_sha,
                head_sha,
            ],
        ),
        1024 * 1024,
        60,
    )
    .await?;
    if mt.success {
        Ok((true, Vec::new()))
    } else {
        // First line is tree OID, subsequent non-empty lines are conflicted paths.
        let conflicts: Vec<String> = String::from_utf8_lossy(&mt.stdout)
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        Ok((false, conflicts))
    }
}

pub async fn resolve_rev_json(git_bin: &str, bare: &Path, rev: &str) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let b_chk = exec(
        git_bin,
        &bare_args(bare, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{rev}")]),
        256,
        15,
    )
    .await?;
    let kind = if b_chk.success {
        "branch"
    } else {
        let t_chk = exec(
            git_bin,
            &bare_args(bare, &["show-ref", "--verify", "--quiet", &format!("refs/tags/{rev}")]),
            256,
            15,
        )
        .await?;
        if t_chk.success { "tag" } else { "commit" }
    };
    Ok(json!({ "rev": rev, "sha": sha, "kind": kind }))
}

pub async fn files_json(git_bin: &str, bare: &Path, rev: &str) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let out = exec(
        git_bin,
        &bare_args(bare, &["ls-tree", "-r", "--name-only", "-z", &sha]),
        32 * 1024 * 1024,
        30,
    )
    .await?;
    const CAP: usize = 50_000;
    let mut files = Vec::new();
    let mut truncated = out.truncated;
    for rec in out.stdout.split(|b| *b == 0) {
        if rec.is_empty() {
            continue;
        }
        if files.len() >= CAP {
            truncated = true;
            break;
        }
        files.push(String::from_utf8_lossy(rec).to_string());
    }
    Ok(json!({ "commit": sha, "files": files, "truncated": truncated }))
}

pub async fn archive_stream(
    git_bin: &str,
    bare: &Path,
    repo: &str,
    rev: &str,
    format: &str,
) -> ApiResult<(String, &'static str, axum::body::Body)> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let (fmt_arg, ext, ctype) = match format {
        "tar.gz" | "tgz" => ("tar.gz", "tar.gz", "application/gzip"),
        "zip" | "" => ("zip", "zip", "application/zip"),
        _ => return Err(ApiError::bad_request("INVALID_FORMAT", "format must be zip or tar.gz")),
    };
    let safe_ref: String = rev
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' })
        .collect();
    let filename = format!("{repo}-{safe_ref}.{ext}");
    let prefix = format!("{repo}-{safe_ref}/");

    let mut child = Command::new(git_bin)
        .args([
            "--git-dir",
            &bare.to_string_lossy(),
            "archive",
            &format!("--format={fmt_arg}"),
            &format!("--prefix={prefix}"),
            &sha,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ApiError::internal(format!("cannot spawn git archive: {e}")))?;
    let stdout = child.stdout.take().expect("piped");
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok((filename, ctype, axum::body::Body::from_stream(ReaderStream::new(stdout))))
}

pub async fn search_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    q: &str,
    regex: bool,
    case_sensitive: bool,
    path_filter: Option<&str>,
) -> ApiResult<Value> {
    let q = q.trim();
    if q.is_empty() {
        return Err(ApiError::bad_request("INVALID_QUERY", "search query must not be empty"));
    }
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let mut args = bare_args(bare, &["grep", "-n", "-I", "-z"]);
    if !regex {
        args.push("-F".to_string());
    } else {
        args.push("-E".to_string());
    }
    if !case_sensitive {
        args.push("-i".to_string());
    }
    args.push("-e".to_string());
    args.push(q.to_string());
    args.push(sha.clone());
    if let Some(pf) = path_filter.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = normalize_rel_path(pf)?;
        if !clean.is_empty() {
            args.push("--".to_string());
            args.push(clean);
        }
    }

    let out = exec(git_bin, &args, 8 * 1024 * 1024, 30).await?;
    let mut by_file: Vec<(String, Vec<Value>)> = Vec::new();
    let mut file_idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut total = 0usize;
    let mut truncated = out.truncated;
    const MAX_TOTAL: usize = 1000;
    const MAX_PER_FILE: usize = 200;

    for line in out.stdout.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, |b| *b == 0);
        let Some(first) = parts.next() else { continue };
        let Some(ln_b) = parts.next() else { continue };
        let Some(txt_b) = parts.next() else { continue };
        let first_s = String::from_utf8_lossy(first);
        let path = first_s
            .split_once(':')
            .map(|(_, p)| p)
            .unwrap_or(&first_s)
            .to_string();
        let line_no: usize = String::from_utf8_lossy(ln_b).trim().parse().unwrap_or(0);
        if line_no == 0 {
            continue;
        }
        total += 1;
        if total > MAX_TOTAL {
            truncated = true;
            continue;
        }
        let idx = *file_idx.entry(path.clone()).or_insert_with(|| {
            by_file.push((path.clone(), Vec::new()));
            by_file.len() - 1
        });
        if by_file[idx].1.len() < MAX_PER_FILE {
            let text: String = String::from_utf8_lossy(txt_b).chars().take(400).collect();
            by_file[idx].1.push(json!({ "line": line_no, "text": text }));
        } else {
            truncated = true;
        }
    }

    let results: Vec<Value> = by_file
        .into_iter()
        .map(|(path, matches)| json!({ "path": path, "matches": matches }))
        .collect();

    Ok(json!({
        "commit": sha,
        "query": q,
        "results": results,
        "total": total,
        "truncated": truncated,
    }))
}

// ------------------------------------------------------ v0.2 write plumbing

pub async fn create_branch(
    git_bin: &str,
    bare: &Path,
    name: &str,
    from: &str,
) -> ApiResult<String> {
    if !valid_refname(name) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {name}")));
    }
    let full = format!("refs/heads/{name}");
    let exists = exec(
        git_bin,
        &bare_args(bare, &["show-ref", "--verify", "--quiet", &full]),
        256,
        15,
    )
    .await?;
    if exists.success {
        return Err(ApiError::conflict("BRANCH_EXISTS", format!("branch {name} already exists")));
    }
    let sha = resolve_commit(git_bin, bare, from).await?;
    let zeros = "0".repeat(40);
    git_ok(git_bin, &bare_args(bare, &["update-ref", &full, &sha, &zeros])).await?;
    Ok(sha)
}

pub async fn delete_branch(
    git_bin: &str,
    bare: &Path,
    name: &str,
    default_branch: &str,
) -> ApiResult<()> {
    if !valid_refname(name) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {name}")));
    }
    if name == default_branch {
        return Err(ApiError::bad_request(
            "PROTECTED_BRANCH",
            format!("cannot delete default branch {default_branch}"),
        ));
    }
    let full = format!("refs/heads/{name}");
    let cur = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &full]),
        256,
        15,
    )
    .await?;
    if !cur.success {
        return Err(ApiError::not_found(&format!("branch {name}")));
    }
    let old = String::from_utf8_lossy(&cur.stdout).trim().to_string();
    git_ok(git_bin, &bare_args(bare, &["update-ref", "-d", &full, &old])).await?;
    Ok(())
}

pub async fn create_tag(
    git_bin: &str,
    bare: &Path,
    name: &str,
    target: &str,
    message: Option<&str>,
    author_name: &str,
    author_email: &str,
) -> ApiResult<String> {
    if !valid_refname(name) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid tag: {name}")));
    }
    let full = format!("refs/tags/{name}");
    let exists = exec(
        git_bin,
        &bare_args(bare, &["show-ref", "--verify", "--quiet", &full]),
        256,
        15,
    )
    .await?;
    if exists.success {
        return Err(ApiError::conflict("TAG_EXISTS", format!("tag {name} already exists")));
    }
    let sha = resolve_commit(git_bin, bare, target).await?;
    let msg = message.map(str::trim).unwrap_or("");
    if msg.is_empty() {
        let zeros = "0".repeat(40);
        git_ok(git_bin, &bare_args(bare, &["update-ref", &full, &sha, &zeros])).await?;
    } else {
        validate_author(author_name, author_email)?;
        let out = exec_ext(
            git_bin,
            &bare_args(bare, &["tag", "-a", name, "-m", msg, &sha]),
            &[
                ("GIT_COMMITTER_NAME", author_name),
                ("GIT_COMMITTER_EMAIL", author_email),
            ],
            None,
            4096,
            30,
        )
        .await?;
        if !out.success {
            return Err(ApiError::internal(format!(
                "git tag failed: {}",
                out.stderr.trim()
            )));
        }
    }
    Ok(sha)
}

pub async fn delete_tag(git_bin: &str, bare: &Path, name: &str) -> ApiResult<()> {
    if !valid_refname(name) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid tag: {name}")));
    }
    let full = format!("refs/tags/{name}");
    let cur = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &full]),
        256,
        15,
    )
    .await?;
    if !cur.success {
        return Err(ApiError::not_found(&format!("tag {name}")));
    }
    let old = String::from_utf8_lossy(&cur.stdout).trim().to_string();
    git_ok(git_bin, &bare_args(bare, &["update-ref", "-d", &full, &old])).await?;
    Ok(())
}

pub async fn set_default_branch(git_bin: &str, bare: &Path, branch: &str) -> ApiResult<()> {
    if !valid_refname(branch) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {branch}")));
    }
    let full = format!("refs/heads/{branch}");
    let exists = exec(
        git_bin,
        &bare_args(bare, &["show-ref", "--verify", "--quiet", &full]),
        256,
        15,
    )
    .await?;
    if !exists.success {
        return Err(ApiError::not_found(&format!("branch {branch}")));
    }
    git_ok(git_bin, &bare_args(bare, &["symbolic-ref", "HEAD", &full])).await?;
    Ok(())
}

pub struct PutContentOpts {
    pub branch: String,
    pub path: String,
    pub content: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub base_oid: Option<String>,
    pub new_branch: Option<String>,
}

pub async fn put_content(
    git_bin: &str,
    cache_root: &Path,
    bare: &Path,
    opts: &PutContentOpts,
) -> ApiResult<(String, String, String)> {
    if !valid_refname(&opts.branch) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {}", opts.branch)));
    }
    if let Some(ref nb) = opts.new_branch {
        if !valid_refname(nb) {
            return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {nb}")));
        }
        let exists = exec(
            git_bin,
            &bare_args(bare, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{nb}")]),
            256,
            15,
        )
        .await?;
        if exists.success {
            return Err(ApiError::conflict("BRANCH_EXISTS", format!("branch {nb} already exists")));
        }
    }
    let path = normalize_rel_path(&opts.path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path required"));
    }
    validate_author(&opts.author_name, &opts.author_email)?;
    let msg = opts.message.trim();
    if msg.is_empty() || msg.len() > 10_000 {
        return Err(ApiError::bad_request("INVALID_MESSAGE", "invalid commit message"));
    }

    let parent_ref = format!("refs/heads/{}", opts.branch);
    let parent_out = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &parent_ref]),
        256,
        15,
    )
    .await?;
    let parent_sha = if parent_out.success {
        Some(String::from_utf8_lossy(&parent_out.stdout).trim().to_string())
    } else {
        None
    };

    // Check base_oid CAS and preserve file mode if editing existing file.
    let mut mode = "100644".to_string();
    if let Some(ref psha) = parent_sha {
        let ls = exec(
            git_bin,
            &bare_args(bare, &["ls-tree", psha, "--", &path]),
            4096,
            15,
        )
        .await?;
        let ls_text = String::from_utf8_lossy(&ls.stdout);
        let cur_line = ls_text.lines().next();
        if let Some(line) = cur_line {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                if parts[1] == "blob" {
                    mode = parts[0].to_string();
                    if let Some(ref want) = opts.base_oid {
                        if !want.is_empty() && parts[2] != want {
                            return Err(ApiError::conflict(
                                "STALE_FILE",
                                "file changed since you opened it",
                            ));
                        }
                    }
                }
            }
        } else if let Some(ref want) = opts.base_oid {
            if !want.is_empty() {
                return Err(ApiError::conflict(
                    "STALE_FILE",
                    "file was removed since you opened it",
                ));
            }
        }
    }

    let hash_out = exec_ext(
        git_bin,
        &bare_args(bare, &["hash-object", "-w", "--stdin"]),
        &[],
        Some(opts.content.as_bytes()),
        1024,
        30,
    )
    .await?;
    if !hash_out.success {
        return Err(ApiError::internal(format!(
            "git hash-object failed: {}",
            hash_out.stderr.trim()
        )));
    }
    let blob_oid = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();

    let idx_dir = cache_root.join(".idx");
    tokio::fs::create_dir_all(&idx_dir).await?;
    let idx_file = idx_dir.join(format!("idx-{}", rand_suffix()));
    let idx_str = idx_file.to_string_lossy().to_string();

    let res = async {
        let idx_env = [("GIT_INDEX_FILE", idx_str.as_str())];
        if let Some(ref psha) = parent_sha {
            let rt = exec_ext(
                git_bin,
                &bare_args(bare, &["read-tree", psha]),
                &idx_env,
                None,
                4096,
                30,
            )
            .await?;
            if !rt.success {
                return Err(ApiError::internal(format!("read-tree failed: {}", rt.stderr.trim())));
            }
        }
        let ui = exec_ext(
            git_bin,
            &bare_args(
                bare,
                &["update-index", "--add", "--cacheinfo", &format!("{mode},{blob_oid},{path}")],
            ),
            &idx_env,
            None,
            4096,
            30,
        )
        .await?;
        if !ui.success {
            return Err(ApiError::internal(format!("update-index failed: {}", ui.stderr.trim())));
        }
        let wt = exec_ext(
            git_bin,
            &bare_args(bare, &["write-tree"]),
            &idx_env,
            None,
            1024,
            30,
        )
        .await?;
        if !wt.success {
            return Err(ApiError::internal(format!("write-tree failed: {}", wt.stderr.trim())));
        }
        let tree_sha = String::from_utf8_lossy(&wt.stdout).trim().to_string();

        let mut ct_args = bare_args(bare, &["commit-tree", &tree_sha]);
        if let Some(ref psha) = parent_sha {
            ct_args.push("-p".to_string());
            ct_args.push(psha.clone());
        }
        let ct = exec_ext(
            git_bin,
            &ct_args,
            &[
                ("GIT_AUTHOR_NAME", opts.author_name.as_str()),
                ("GIT_AUTHOR_EMAIL", opts.author_email.as_str()),
                ("GIT_COMMITTER_NAME", opts.author_name.as_str()),
                ("GIT_COMMITTER_EMAIL", opts.author_email.as_str()),
            ],
            Some(msg.as_bytes()),
            1024,
            30,
        )
        .await?;
        if !ct.success {
            return Err(ApiError::internal(format!("commit-tree failed: {}", ct.stderr.trim())));
        }
        let new_commit = String::from_utf8_lossy(&ct.stdout).trim().to_string();

        let target_branch = opts.new_branch.as_deref().unwrap_or(&opts.branch);
        let target_ref = format!("refs/heads/{target_branch}");
        let old_expected = if opts.new_branch.is_some() {
            "0".repeat(40)
        } else {
            parent_sha.clone().unwrap_or_else(|| "0".repeat(40))
        };
        let ur = exec(
            git_bin,
            &bare_args(bare, &["update-ref", &target_ref, &new_commit, &old_expected]),
            4096,
            30,
        )
        .await?;
        if !ur.success {
            return Err(ApiError::conflict(
                "STALE_FILE",
                format!("branch updated concurrently: {}", ur.stderr.trim()),
            ));
        }
        Ok((new_commit, target_branch.to_string(), blob_oid))
    }
    .await;

    let _ = tokio::fs::remove_file(&idx_file).await;
    res
}

pub struct DeleteContentOpts {
    pub branch: String,
    pub path: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
}

pub async fn delete_content(
    git_bin: &str,
    cache_root: &Path,
    bare: &Path,
    opts: &DeleteContentOpts,
) -> ApiResult<String> {
    if !valid_refname(&opts.branch) {
        return Err(ApiError::bad_request("INVALID_REF", format!("invalid branch: {}", opts.branch)));
    }
    let path = normalize_rel_path(&opts.path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path required"));
    }
    validate_author(&opts.author_name, &opts.author_email)?;
    let msg = opts.message.trim();
    if msg.is_empty() || msg.len() > 10_000 {
        return Err(ApiError::bad_request("INVALID_MESSAGE", "invalid commit message"));
    }

    let target_ref = format!("refs/heads/{}", opts.branch);
    let parent_out = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &target_ref]),
        256,
        15,
    )
    .await?;
    if !parent_out.success {
        return Err(ApiError::not_found(&format!("branch {}", opts.branch)));
    }
    let parent_sha = String::from_utf8_lossy(&parent_out.stdout).trim().to_string();

    // Find all blob paths matching exact path or directory prefix.
    let ls = exec(
        git_bin,
        &bare_args(bare, &["ls-tree", "-r", "--name-only", "-z", &parent_sha, "--", &path]),
        8 * 1024 * 1024,
        30,
    )
    .await?;
    let to_remove: Vec<String> = ls
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect();
    if to_remove.is_empty() {
        return Err(ApiError::not_found(&path));
    }

    let idx_dir = cache_root.join(".idx");
    tokio::fs::create_dir_all(&idx_dir).await?;
    let idx_file = idx_dir.join(format!("idx-{}", rand_suffix()));
    let idx_str = idx_file.to_string_lossy().to_string();

    let res = async {
        let idx_env = [("GIT_INDEX_FILE", idx_str.as_str())];
        let rt = exec_ext(
            git_bin,
            &bare_args(bare, &["read-tree", &parent_sha]),
            &idx_env,
            None,
            4096,
            30,
        )
        .await?;
        if !rt.success {
            return Err(ApiError::internal(format!("read-tree failed: {}", rt.stderr.trim())));
        }
        let mut rm_input = Vec::new();
        for p in &to_remove {
            rm_input.extend_from_slice(b"0 0000000000000000000000000000000000000000\t");
            rm_input.extend_from_slice(p.as_bytes());
            rm_input.push(b'\n');
        }
        let ui = exec_ext(
            git_bin,
            &bare_args(bare, &["update-index", "--index-info"]),
            &idx_env,
            Some(&rm_input),
            4096,
            30,
        )
        .await?;
        if !ui.success {
            return Err(ApiError::internal(format!("update-index failed: {}", ui.stderr.trim())));
        }
        let wt = exec_ext(
            git_bin,
            &bare_args(bare, &["write-tree"]),
            &idx_env,
            None,
            1024,
            30,
        )
        .await?;
        if !wt.success {
            return Err(ApiError::internal(format!("write-tree failed: {}", wt.stderr.trim())));
        }
        let tree_sha = String::from_utf8_lossy(&wt.stdout).trim().to_string();
        let ct = exec_ext(
            git_bin,
            &bare_args(bare, &["commit-tree", &tree_sha, "-p", &parent_sha]),
            &[
                ("GIT_AUTHOR_NAME", opts.author_name.as_str()),
                ("GIT_AUTHOR_EMAIL", opts.author_email.as_str()),
                ("GIT_COMMITTER_NAME", opts.author_name.as_str()),
                ("GIT_COMMITTER_EMAIL", opts.author_email.as_str()),
            ],
            Some(msg.as_bytes()),
            1024,
            30,
        )
        .await?;
        if !ct.success {
            return Err(ApiError::internal(format!("commit-tree failed: {}", ct.stderr.trim())));
        }
        let new_commit = String::from_utf8_lossy(&ct.stdout).trim().to_string();
        let ur = exec(
            git_bin,
            &bare_args(bare, &["update-ref", &target_ref, &new_commit, &parent_sha]),
            4096,
            30,
        )
        .await?;
        if !ur.success {
            return Err(ApiError::conflict("STALE_FILE", "branch updated concurrently"));
        }
        Ok(new_commit)
    }
    .await;

    let _ = tokio::fs::remove_file(&idx_file).await;
    res
}

pub struct MergeOpts {
    pub base: String,
    pub head: String,
    pub strategy: String,
    pub message: Option<String>,
    pub author_name: String,
    pub author_email: String,
    pub delete_head: bool,
    pub default_branch: String,
}

pub async fn merge_branches(
    git_bin: &str,
    bare: &Path,
    opts: &MergeOpts,
) -> ApiResult<(String, bool)> {
    if !valid_refname(&opts.base) || !valid_refname(&opts.head) {
        return Err(ApiError::bad_request("INVALID_REF", "invalid branch name"));
    }
    validate_author(&opts.author_name, &opts.author_email)?;
    let base_ref = format!("refs/heads/{}", opts.base);
    let base_out = exec(
        git_bin,
        &bare_args(bare, &["rev-parse", "--verify", "--quiet", &base_ref]),
        256,
        15,
    )
    .await?;
    if !base_out.success {
        return Err(ApiError::not_found(&format!("branch {}", opts.base)));
    }
    let base_sha = String::from_utf8_lossy(&base_out.stdout).trim().to_string();
    let head_sha = resolve_commit(git_bin, bare, &opts.head).await?;

    // Check if head is already an ancestor of base.
    let head_in_base = exec(
        git_bin,
        &bare_args(bare, &["merge-base", "--is-ancestor", &head_sha, &base_sha]),
        256,
        15,
    )
    .await?;
    if head_in_base.success {
        return Err(ApiError::conflict("NOTHING_TO_MERGE", "head is already merged into base"));
    }

    // Check if base is an ancestor of head (fast-forward possible).
    let base_in_head = exec(
        git_bin,
        &bare_args(bare, &["merge-base", "--is-ancestor", &base_sha, &head_sha]),
        256,
        15,
    )
    .await?;
    let can_ff = base_in_head.success;

    let (new_commit, fast_forward) = match opts.strategy.as_str() {
        "ff" => {
            if !can_ff {
                return Err(ApiError::conflict(
                    "NOT_FAST_FORWARD",
                    "cannot fast-forward: base has diverged from head",
                ));
            }
            git_ok(
                git_bin,
                &bare_args(bare, &["update-ref", &base_ref, &head_sha, &base_sha]),
            )
            .await?;
            (head_sha.clone(), true)
        }
        "merge" | "" => {
            if can_ff {
                git_ok(
                    git_bin,
                    &bare_args(bare, &["update-ref", &base_ref, &head_sha, &base_sha]),
                )
                .await?;
                (head_sha.clone(), true)
            } else {
                let mt = exec(
                    git_bin,
                    &bare_args(
                        bare,
                        &[
                            "merge-tree",
                            "--write-tree",
                            "--name-only",
                            "--no-messages",
                            &base_sha,
                            &head_sha,
                        ],
                    ),
                    1024 * 1024,
                    60,
                )
                .await?;
                if !mt.success {
                    let conflicts: Vec<String> = String::from_utf8_lossy(&mt.stdout)
                        .lines()
                        .skip(1)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .collect();
                    return Err(ApiError::conflict("MERGE_CONFLICT", "merge has conflicts")
                        .with_extra("conflicts", json!(conflicts)));
                }
                let tree_sha = String::from_utf8_lossy(&mt.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let default_msg = format!("Merge branch '{}' into {}", opts.head, opts.base);
                let msg = opts
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&default_msg);
                let ct = exec_ext(
                    git_bin,
                    &bare_args(
                        bare,
                        &["commit-tree", &tree_sha, "-p", &base_sha, "-p", &head_sha],
                    ),
                    &[
                        ("GIT_AUTHOR_NAME", opts.author_name.as_str()),
                        ("GIT_AUTHOR_EMAIL", opts.author_email.as_str()),
                        ("GIT_COMMITTER_NAME", opts.author_name.as_str()),
                        ("GIT_COMMITTER_EMAIL", opts.author_email.as_str()),
                    ],
                    Some(msg.as_bytes()),
                    1024,
                    30,
                )
                .await?;
                if !ct.success {
                    return Err(ApiError::internal(format!("commit-tree failed: {}", ct.stderr.trim())));
                }
                let csha = String::from_utf8_lossy(&ct.stdout).trim().to_string();
                git_ok(
                    git_bin,
                    &bare_args(bare, &["update-ref", &base_ref, &csha, &base_sha]),
                )
                .await?;
                (csha, false)
            }
        }
        "squash" => {
            let mt = exec(
                git_bin,
                &bare_args(
                    bare,
                    &[
                        "merge-tree",
                        "--write-tree",
                        "--name-only",
                        "--no-messages",
                        &base_sha,
                        &head_sha,
                    ],
                ),
                1024 * 1024,
                60,
            )
            .await?;
            if !mt.success {
                let conflicts: Vec<String> = String::from_utf8_lossy(&mt.stdout)
                    .lines()
                    .skip(1)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                return Err(ApiError::conflict("MERGE_CONFLICT", "merge has conflicts")
                    .with_extra("conflicts", json!(conflicts)));
            }
            let tree_sha = String::from_utf8_lossy(&mt.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let default_msg = format!("Squash merge '{}' into {}", opts.head, opts.base);
            let msg = opts
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_msg);
            let ct = exec_ext(
                git_bin,
                &bare_args(bare, &["commit-tree", &tree_sha, "-p", &base_sha]),
                &[
                    ("GIT_AUTHOR_NAME", opts.author_name.as_str()),
                    ("GIT_AUTHOR_EMAIL", opts.author_email.as_str()),
                    ("GIT_COMMITTER_NAME", opts.author_name.as_str()),
                    ("GIT_COMMITTER_EMAIL", opts.author_email.as_str()),
                ],
                Some(msg.as_bytes()),
                1024,
                30,
            )
            .await?;
            if !ct.success {
                return Err(ApiError::internal(format!("commit-tree failed: {}", ct.stderr.trim())));
            }
            let csha = String::from_utf8_lossy(&ct.stdout).trim().to_string();
            git_ok(
                git_bin,
                &bare_args(bare, &["update-ref", &base_ref, &csha, &base_sha]),
            )
            .await?;
            (csha, false)
        }
        other => {
            return Err(ApiError::bad_request(
                "INVALID_STRATEGY",
                format!("unknown merge strategy: {other}"),
            ));
        }
    };

    if opts.delete_head && opts.head != opts.base && opts.head != opts.default_branch {
        let _ = delete_branch(git_bin, bare, &opts.head, &opts.default_branch).await;
    }

    Ok((new_commit, fast_forward))
}
