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

async fn resolve_commit(git_bin: &str, bare: &Path, rev: &str) -> ApiResult<String> {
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
        "size": size,
        "binary": binary,
        "truncated": out.truncated,
        "content": if binary { Value::Null } else { json!(String::from_utf8_lossy(&out.stdout).to_string()) },
    }))
}

const LOG_FMT: &str = "--format=%H%x1f%h%x1f%an%x1f%ae%x1f%aI%x1f%s%x1f%b%x1e";

fn parse_log_records(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() < 6 {
            continue;
        }
        out.push(json!({
            "sha": f[0].trim(),
            "short": f[1].trim(),
            "author": f[2],
            "email": f[3],
            "date": f[4],
            "subject": f[5],
            "body": f.get(6).copied().unwrap_or("").trim_end(),
        }));
    }
    out
}

pub async fn log_json(
    git_bin: &str,
    bare: &Path,
    rev: &str,
    limit: usize,
    skip: usize,
) -> ApiResult<Value> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let limit = limit.clamp(1, 200);
    let args = bare_args(
        bare,
        &[
            "log",
            LOG_FMT,
            &format!("-n{limit}"),
            &format!("--skip={skip}"),
            &sha,
        ],
    );
    let out = exec(git_bin, &args, 16 * 1024 * 1024, 60).await?;
    if !out.success && !out.truncated {
        return Err(ApiError::internal(format!(
            "git log failed: {}",
            out.stderr.trim()
        )));
    }
    Ok(json!({
        "ref": rev,
        "commit": sha,
        "commits": parse_log_records(&String::from_utf8_lossy(&out.stdout)),
        "limit": limit,
        "skip": skip,
    }))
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
    let stat_out = exec(
        git_bin,
        &bare_args(bare, &["diff-tree", "--no-commit-id", "--root", "-r", "--stat", &sha]),
        256 * 1024,
        60,
    )
    .await?;
    let patch_out = exec(
        git_bin,
        &bare_args(bare, &["diff-tree", "--no-commit-id", "--root", "-r", "-p", &sha]),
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
        "stat": String::from_utf8_lossy(&stat_out.stdout).to_string(),
        "stat_truncated": stat_out.truncated,
        "patch": String::from_utf8_lossy(&patch_out.stdout).to_string(),
        "patch_truncated": patch_out.truncated,
    }))
}

pub async fn refs_json(git_bin: &str, bare: &Path) -> ApiResult<Value> {
    let mut branches = Vec::new();
    let b_out = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)%09%(objectname)%09%(objectname:short)%09%(committerdate:iso8601)",
                "refs/heads/",
            ],
        ),
        4 * 1024 * 1024,
        30,
    )
    .await?;
    for line in String::from_utf8_lossy(&b_out.stdout).lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 4 {
            branches.push(json!({
                "name": f[0], "sha": f[1], "short": f[2], "date": f[3],
            }));
        }
    }
    let mut tags = Vec::new();
    let t_out = exec(
        git_bin,
        &bare_args(
            bare,
            &[
                "for-each-ref",
                "--sort=-creatordate",
                "--format=%(refname:short)%09%(objectname)%09%(objectname:short)%09%(creatordate:iso8601)",
                "refs/tags/",
            ],
        ),
        4 * 1024 * 1024,
        30,
    )
    .await?;
    for line in String::from_utf8_lossy(&t_out.stdout).lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 4 {
            tags.push(json!({
                "name": f[0], "sha": f[1], "short": f[2], "date": f[3],
            }));
        }
    }
    let head_out = exec(
        git_bin,
        &bare_args(bare, &["symbolic-ref", "--short", "-q", "HEAD"]),
        1024,
        30,
    )
    .await?;
    let mut default_branch =
        String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    if default_branch.is_empty() {
        if let Some(b) = branches.first() {
            default_branch = b["name"].as_str().unwrap_or("main").to_string();
        } else {
            default_branch = "main".to_string();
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
