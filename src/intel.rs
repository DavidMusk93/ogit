//! Code intelligence engine: per-commit symbol indexing, dependency resolution,
//! definition/reference lookup, co-change analysis, and repository insights.
//!
//! Zero external parser crates: uses fast, deterministic line-oriented
//! extractors over a single `git cat-file --batch` pass, cached on disk under
//! `{cache_root}/.analysis/<repo>/<sha>.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::{ApiError, ApiResult};
use crate::gitx::{exec_raw, normalize_rel_path, rand_suffix, resolve_commit};

const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_INDEX_FILES: usize = 20_000;
const MAX_TOTAL_BYTES: usize = 96 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub line: usize,
    pub depth: usize,
    pub lang: String,
    pub container: Option<String>,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportEdge {
    pub raw: String,
    pub line: usize,
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub lang: String,
    pub bytes: usize,
    pub lines: usize,
    pub symbol_count: usize,
    pub imports: Vec<ImportEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LangStat {
    pub name: String,
    pub bytes: u64,
    pub files: usize,
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoIndex {
    pub commit: String,
    pub indexed_files: usize,
    pub total_files: usize,
    pub total_bytes: u64,
    pub languages: Vec<LangStat>,
    pub files: Vec<FileEntry>,
    pub symbols: Vec<SymbolEntry>,
}

pub fn detect_lang(path: &str) -> Option<(&'static str, &'static str)> {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base {
        "Dockerfile" | "Containerfile" => return Some(("Dockerfile", "#384D54")),
        "Makefile" | "GNUmakefile" => return Some(("Makefile", "#427819")),
        "Cargo.toml" => return Some(("TOML", "#9C4221")),
        _ => {}
    }
    let ext = base.rsplit('.').next()?.to_ascii_lowercase();
    if ext == base.to_ascii_lowercase() {
        return None;
    }
    match ext.as_str() {
        "rs" => Some(("Rust", "#DEA584")),
        "go" => Some(("Go", "#00ADD8")),
        "py" | "pyi" => Some(("Python", "#3572A5")),
        "ts" | "tsx" | "mts" | "cts" => Some(("TypeScript", "#3178C6")),
        "js" | "jsx" | "mjs" | "cjs" => Some(("JavaScript", "#F1E05A")),
        "c" | "h" => Some(("C", "#555555")),
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Some(("C++", "#F34B7D")),
        "java" => Some(("Java", "#B07219")),
        "kt" | "kts" => Some(("Kotlin", "#A97BFF")),
        "cs" => Some(("C#", "#178600")),
        "swift" => Some(("Swift", "#F05138")),
        "rb" => Some(("Ruby", "#701516")),
        "php" => Some(("PHP", "#4F5D95")),
        "sh" | "bash" | "zsh" => Some(("Shell", "#89E051")),
        "lua" => Some(("Lua", "#000080")),
        "scala" => Some(("Scala", "#C22D40")),
        "md" | "markdown" => Some(("Markdown", "#083FA1")),
        "html" | "htm" => Some(("HTML", "#E34C26")),
        "css" | "scss" | "less" => Some(("CSS", "#563D7C")),
        "json" => Some(("JSON", "#292929")),
        "toml" => Some(("TOML", "#9C4221")),
        "yaml" | "yml" => Some(("YAML", "#CB171E")),
        "sql" => Some(("SQL", "#E38C00")),
        _ => None,
    }
}

fn is_code_indexed_lang(lang: &str) -> bool {
    matches!(
        lang,
        "Rust"
            | "Go"
            | "Python"
            | "TypeScript"
            | "JavaScript"
            | "C"
            | "C++"
            | "Java"
            | "Kotlin"
            | "C#"
            | "Swift"
            | "Ruby"
            | "PHP"
            | "Shell"
            | "Lua"
            | "Scala"
            | "Markdown"
    )
}

fn cache_path(cache_root: &Path, repo: &str, sha: &str) -> PathBuf {
    cache_root
        .join(".analysis")
        .join(repo)
        .join(format!("{sha}.json"))
}

pub async fn get_or_build_index(
    git_bin: &str,
    cache_root: &Path,
    repo: &str,
    bare: &Path,
    rev: &str,
) -> ApiResult<RepoIndex> {
    let sha = resolve_commit(git_bin, bare, rev).await?;
    let cpath = cache_path(cache_root, repo, &sha);
    if let Ok(bytes) = tokio::fs::read(&cpath).await {
        if let Ok(idx) = serde_json::from_slice::<RepoIndex>(&bytes) {
            return Ok(idx);
        }
    }
    let idx = build_index(git_bin, bare, &sha).await?;
    if let Some(parent) = cpath.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Ok(encoded) = serde_json::to_vec(&idx) {
        let tmp = cpath.with_extension(format!("json.tmp.{}", rand_suffix()));
        if tokio::fs::write(&tmp, &encoded).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &cpath).await;
        }
    }
    Ok(idx)
}

struct TreeBlob {
    oid: String,
    size: usize,
    path: String,
    lang: &'static str,
}

async fn build_index(git_bin: &str, bare: &Path, sha: &str) -> ApiResult<RepoIndex> {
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

    let mut all_paths: HashSet<String> = HashSet::new();
    let mut lang_totals: HashMap<(&'static str, &'static str), (u64, usize)> = HashMap::new();
    let mut total_files: usize = 0;
    let mut total_bytes: u64 = 0;
    let mut to_read: Vec<TreeBlob> = Vec::new();
    let mut queued_bytes: usize = 0;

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
        let oid = parts[2].to_string();
        let size: usize = parts[3].parse().unwrap_or(0);
        total_files += 1;
        total_bytes += size as u64;
        all_paths.insert(path.clone());

        if let Some((lang, color)) = detect_lang(&path) {
            let entry = lang_totals.entry((lang, color)).or_insert((0, 0));
            entry.0 += size as u64;
            entry.1 += 1;
            if is_code_indexed_lang(lang)
                && size <= MAX_FILE_BYTES
                && to_read.len() < MAX_INDEX_FILES
                && queued_bytes + size <= MAX_TOTAL_BYTES
            {
                queued_bytes += size;
                to_read.push(TreeBlob {
                    oid,
                    size,
                    path,
                    lang,
                });
            }
        }
    }

    let mut languages: Vec<LangStat> = lang_totals
        .into_iter()
        .map(|((name, color), (bytes, files))| LangStat {
            name: name.to_string(),
            bytes,
            files,
            color: color.to_string(),
        })
        .collect();
    languages.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));

    let blobs = batch_read_blobs(git_bin, bare, &to_read).await?;

    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut files: Vec<FileEntry> = Vec::with_capacity(to_read.len());

    // Precompute basename -> paths map for C/C++ header resolution and crate roots for Rust.
    let mut basename_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut rust_roots: Vec<String> = Vec::new();
    let mut go_dir_first: HashMap<String, String> = HashMap::new();
    let mut sorted_paths: Vec<&String> = all_paths.iter().collect();
    sorted_paths.sort();
    for p in &sorted_paths {
        let base = p.rsplit('/').next().unwrap_or(p.as_str()).to_string();
        basename_map.entry(base).or_default().push((*p).clone());
        if p.ends_with("/lib.rs")
            || p.ends_with("/main.rs")
            || p.as_str() == "src/lib.rs"
            || p.as_str() == "src/main.rs"
        {
            if let Some((dir, _)) = p.rsplit_once('/') {
                if !rust_roots.iter().any(|r| r == dir) {
                    rust_roots.push(dir.to_string());
                }
            }
        }
        if p.ends_with(".go") && !p.ends_with("_test.go") {
            let dir = p.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            go_dir_first
                .entry(dir.to_string())
                .or_insert_with(|| (*p).clone());
        }
    }
    if rust_roots.is_empty() {
        rust_roots.push("src".to_string());
    }

    for (tb, content_opt) in to_read.iter().zip(blobs.into_iter()) {
        let Some(text) = content_opt else {
            continue;
        };
        let line_count = text.lines().count();
        let file_syms = extract_symbols(&tb.path, tb.lang, &text);
        let raw_imports = extract_imports(tb.lang, &text);
        let imports: Vec<ImportEdge> = raw_imports
            .into_iter()
            .map(|(raw, line)| {
                let target = resolve_import(
                    tb.lang,
                    &tb.path,
                    &raw,
                    &all_paths,
                    &basename_map,
                    &rust_roots,
                    &go_dir_first,
                );
                ImportEdge { raw, line, target }
            })
            .collect();
        let sym_count = file_syms.len();
        symbols.extend(file_syms);
        files.push(FileEntry {
            path: tb.path.clone(),
            lang: tb.lang.to_string(),
            bytes: tb.size,
            lines: line_count,
            symbol_count: sym_count,
            imports,
        });
    }

    Ok(RepoIndex {
        commit: sha.to_string(),
        indexed_files: files.len(),
        total_files,
        total_bytes,
        languages,
        files,
        symbols,
    })
}

async fn batch_read_blobs(
    git_bin: &str,
    bare: &Path,
    blobs: &[TreeBlob],
) -> ApiResult<Vec<Option<String>>> {
    if blobs.is_empty() {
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

    let mut input = String::with_capacity(blobs.len() * 42);
    for b in blobs {
        input.push_str(&b.oid);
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
                let has_nul = slice.iter().take(4096).any(|b| *b == 0);
                if !has_nul {
                    if let Ok(s) = std::str::from_utf8(slice) {
                        results.push(Some(s.to_string()));
                        continue;
                    }
                }
                results.push(None);
            } else {
                results.push(None);
                break;
            }
        } else {
            results.push(None);
        }
    }
    Ok(results)
}

// --------------------------------------------------------- symbol extractors

fn preview_line(line: &str) -> String {
    line.trim().chars().take(200).collect()
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == '$'
}

fn is_ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

fn take_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if i == 0 {
            if !is_ident_start(c) {
                return None;
            }
        } else if !is_ident_cont(c) {
            break;
        }
        end = i + c.len_utf8();
    }
    if end > 0 { Some(&s[..end]) } else { None }
}

fn strip_rust_vis(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("pub(") {
            if let Some(end) = rest.find(')') {
                s = &rest[end + 1..];
                continue;
            }
        }
        for kw in ["pub ", "async ", "unsafe ", "const ", "extern "] {
            if let Some(rest) = s.strip_prefix(kw) {
                if kw == "extern " && rest.trim_start().starts_with('"') {
                    if let Some(q1) = rest.find('"') {
                        if let Some(q2) = rest[q1 + 1..].find('"') {
                            s = &rest[q1 + 1 + q2 + 1..];
                            continue;
                        }
                    }
                }
                s = rest;
                continue;
            }
        }
        break;
    }
    s.trim_start()
}

pub fn extract_symbols(path: &str, lang: &str, text: &str) -> Vec<SymbolEntry> {
    match lang {
        "Rust" => extract_rust(path, text),
        "Go" => extract_go(path, text),
        "Python" => extract_python(path, text),
        "TypeScript" | "JavaScript" => extract_jsts(path, lang, text),
        "C" | "C++" => extract_c_cpp(path, lang, text),
        "Markdown" => extract_markdown(path, text),
        _ => extract_generic(path, lang, text),
    }
}

fn push_sym(
    out: &mut Vec<SymbolEntry>,
    name: &str,
    kind: &str,
    path: &str,
    line: usize,
    depth: usize,
    lang: &str,
    container: Option<String>,
    raw_line: &str,
) {
    if name.is_empty() || name == "_" {
        return;
    }
    out.push(SymbolEntry {
        name: name.to_string(),
        kind: kind.to_string(),
        path: path.to_string(),
        line,
        depth,
        lang: lang.to_string(),
        container,
        preview: preview_line(raw_line),
    });
}

fn extract_rust(path: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut brace_depth: i32 = 0;
    let mut impl_stack: Vec<(i32, String)> = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        while let Some((d, _)) = impl_stack.last() {
            if brace_depth <= *d {
                impl_stack.pop();
            } else {
                break;
            }
        }
        let container = impl_stack.last().map(|(_, c)| c.clone());
        let depth = if container.is_some() { 1 } else { 0 };

        let s = strip_rust_vis(trimmed);
        if let Some(rest) = s.strip_prefix("fn ") {
            if let Some(name) = take_ident(rest) {
                let kind = if container.is_some() { "method" } else { "function" };
                push_sym(&mut out, name, kind, path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("struct ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "struct", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("enum ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "enum", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("trait ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "trait", path, line_no, depth, "Rust", container.clone(), raw);
                if trimmed.contains('{') {
                    impl_stack.push((brace_depth, name.to_string()));
                }
            }
        } else if let Some(rest) = s.strip_prefix("type ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "type", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("mod ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "module", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("macro_rules!") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "macro", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = s.strip_prefix("static ") {
            let rest = rest.strip_prefix("mut ").unwrap_or(rest);
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "var", path, line_no, depth, "Rust", container.clone(), raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("const ").or_else(|| trimmed.strip_prefix("pub const ")) {
            if !rest.starts_with("fn ") {
                if let Some(name) = take_ident(rest) {
                    push_sym(&mut out, name, "const", path, line_no, depth, "Rust", container.clone(), raw);
                }
            }
        } else if let Some(rest) = s.strip_prefix("impl") {
            if rest.starts_with(' ') || rest.starts_with('<') {
                let target = extract_rust_impl_target(rest);
                if let Some(t) = target {
                    push_sym(&mut out, &t, "impl", path, line_no, 0, "Rust", None, raw);
                    if trimmed.contains('{') {
                        impl_stack.push((brace_depth, t));
                    }
                }
            }
        }

        for ch in trimmed.chars() {
            if ch == '{' {
                brace_depth += 1;
            } else if ch == '}' {
                brace_depth = (brace_depth - 1).max(0);
            }
        }
    }
    out
}

fn extract_rust_impl_target(rest: &str) -> Option<String> {
    let mut s = rest.trim_start();
    if s.starts_with('<') {
        let mut depth = 0i32;
        let mut end = 0;
        for (i, c) in s.char_indices() {
            if c == '<' {
                depth += 1;
            } else if c == '>' {
                depth -= 1;
                if depth == 0 {
                    end = i + 1;
                    break;
                }
            }
        }
        if end > 0 {
            s = s[end..].trim_start();
        }
    }
    let before_brace = s.split('{').next().unwrap_or(s).split(" where ").next().unwrap_or(s);
    let target_part = if let Some((_, rhs)) = before_brace.rsplit_once(" for ") {
        rhs.trim()
    } else {
        before_brace.trim()
    };
    let clean = target_part.split('<').next().unwrap_or(target_part).trim();
    let ident = clean.rsplit("::").next().unwrap_or(clean).trim();
    take_ident(ident).map(|x| x.to_string())
}

fn extract_go(path: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("func ") {
            let rest = rest.trim_start();
            if let Some(after_paren) = rest.strip_prefix('(') {
                if let Some(close) = after_paren.find(')') {
                    let recv = after_paren[..close].trim();
                    let recv_type = recv
                        .split_whitespace()
                        .last()
                        .unwrap_or("")
                        .trim_start_matches('*');
                    let after = after_paren[close + 1..].trim_start();
                    if let Some(name) = take_ident(after) {
                        let container = if recv_type.is_empty() {
                            None
                        } else {
                            Some(recv_type.to_string())
                        };
                        push_sym(&mut out, name, "method", path, line_no, 1, "Go", container, raw);
                    }
                }
            } else if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "function", path, line_no, 0, "Go", None, raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("type ") {
            if let Some(name) = take_ident(rest) {
                let after = rest[name.len()..].trim_start();
                let kind = if after.starts_with("struct") {
                    "struct"
                } else if after.starts_with("interface") {
                    "interface"
                } else {
                    "type"
                };
                push_sym(&mut out, name, kind, path, line_no, 0, "Go", None, raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("const ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "const", path, line_no, 0, "Go", None, raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("var ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "var", path, line_no, 0, "Go", None, raw);
            }
        }
    }
    out
}

fn extract_python(path: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut class_stack: Vec<(usize, String)> = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        while let Some((ci, _)) = class_stack.last() {
            if indent <= *ci {
                class_stack.pop();
            } else {
                break;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("class ") {
            if let Some(name) = take_ident(rest) {
                let container = class_stack.last().map(|(_, c)| c.clone());
                let depth = class_stack.len();
                push_sym(&mut out, name, "class", path, line_no, depth, "Python", container, raw);
                class_stack.push((indent, name.to_string()));
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("async def ")
            .or_else(|| trimmed.strip_prefix("def "))
        {
            if let Some(name) = take_ident(rest) {
                let container = class_stack.last().map(|(_, c)| c.clone());
                let kind = if container.is_some() { "method" } else { "function" };
                let depth = class_stack.len();
                push_sym(&mut out, name, kind, path, line_no, depth, "Python", container, raw);
            }
        }
    }
    out
}

fn extract_jsts(path: &str, lang: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            continue;
        }
        let mut s = trimmed;
        for kw in ["export default ", "export ", "declare ", "async ", "abstract "] {
            if let Some(r) = s.strip_prefix(kw) {
                s = r.trim_start();
            }
        }
        if let Some(rest) = s.strip_prefix("function ").or_else(|| s.strip_prefix("function* ")) {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "function", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = s.strip_prefix("class ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "class", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = s.strip_prefix("interface ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "interface", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = s.strip_prefix("type ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "type", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = s.strip_prefix("enum ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "enum", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = s
            .strip_prefix("const ")
            .or_else(|| s.strip_prefix("let "))
            .or_else(|| s.strip_prefix("var "))
        {
            if let Some(name) = take_ident(rest) {
                let after = rest[name.len()..].trim_start();
                if after.starts_with('=') || after.starts_with(':') {
                    let is_fn = raw.contains("=>") || raw.contains("function(") || raw.contains("function (");
                    let indent = raw.len() - raw.trim_start().len();
                    if is_fn {
                        push_sym(&mut out, name, "function", path, line_no, usize::from(indent > 0), lang, None, raw);
                    } else if indent == 0 && s.starts_with("const ") {
                        push_sym(&mut out, name, "const", path, line_no, 0, lang, None, raw);
                    }
                }
            }
        }
    }
    out
}

fn extract_c_cpp(path: &str, lang: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("#define ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "macro", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("struct ") {
            if let Some(name) = take_ident(rest) {
                if !trimmed.ends_with(';') || trimmed.contains('{') {
                    push_sym(&mut out, name, "struct", path, line_no, 0, lang, None, raw);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("class ") {
            if let Some(name) = take_ident(rest) {
                if !trimmed.ends_with(';') || trimmed.contains('{') {
                    push_sym(&mut out, name, "class", path, line_no, 0, lang, None, raw);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("enum ") {
            let rest = rest.strip_prefix("class ").unwrap_or(rest);
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "enum", path, line_no, 0, lang, None, raw);
            }
        } else if let Some(rest) = trimmed.strip_prefix("namespace ") {
            if let Some(name) = take_ident(rest) {
                push_sym(&mut out, name, "module", path, line_no, 0, lang, None, raw);
            }
        } else if !raw.starts_with([' ', '\t']) && trimmed.contains('(') && !trimmed.starts_with('#') {
            if let Some(paren) = trimmed.find('(') {
                let before = trimmed[..paren].trim_end();
                if let Some(tok) = before.split_whitespace().last() {
                    let tok = tok.trim_start_matches(['*', '&']);
                    let name = tok.rsplit("::").next().unwrap_or(tok);
                    if !matches!(name, "if" | "for" | "while" | "switch" | "return" | "sizeof") {
                        if let Some(id) = take_ident(name) {
                            if trimmed.ends_with('{') || trimmed.ends_with(')') {
                                push_sym(&mut out, id, "function", path, line_no, 0, lang, None, raw);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn extract_markdown(path: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, raw) in text.lines().enumerate() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let title = trimmed[hashes + 1..].trim().trim_end_matches('#').trim();
            if !title.is_empty() {
                push_sym(
                    &mut out,
                    title,
                    "heading",
                    path,
                    idx + 1,
                    hashes - 1,
                    "Markdown",
                    None,
                    raw,
                );
            }
        }
    }
    out
}

fn extract_generic(path: &str, lang: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let mut s = trimmed;
        for kw in [
            "public ",
            "private ",
            "protected ",
            "internal ",
            "static ",
            "final ",
            "abstract ",
            "override ",
            "suspend ",
            "local ",
        ] {
            if let Some(r) = s.strip_prefix(kw) {
                s = r.trim_start();
            }
        }
        let patterns: &[(&str, &str)] = &[
            ("class ", "class"),
            ("interface ", "interface"),
            ("trait ", "trait"),
            ("struct ", "struct"),
            ("enum ", "enum"),
            ("object ", "class"),
            ("module ", "module"),
            ("function ", "function"),
            ("fun ", "function"),
            ("func ", "function"),
            ("def ", "function"),
        ];
        let mut matched = false;
        for (pat, kind) in patterns {
            if let Some(rest) = s.strip_prefix(pat) {
                if let Some(name) = take_ident(rest) {
                    push_sym(&mut out, name, kind, path, line_no, 0, lang, None, raw);
                    matched = true;
                    break;
                }
            }
        }
        if !matched && lang == "Shell" && trimmed.contains("()") {
            if let Some(before) = trimmed.split("()").next() {
                let before = before.strip_prefix("function ").unwrap_or(before).trim();
                if let Some(name) = take_ident(before) {
                    if name == before {
                        push_sym(&mut out, name, "function", path, line_no, 0, lang, None, raw);
                    }
                }
            }
        }
    }
    out
}

// --------------------------------------------------------- import extractors

fn extract_imports(lang: &str, text: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    match lang {
        "Rust" => {
            for (idx, raw) in text.lines().enumerate() {
                let t = raw.trim();
                let s = strip_rust_vis(t);
                if let Some(rest) = s.strip_prefix("mod ") {
                    if let Some(name) = take_ident(rest) {
                        if rest[name.len()..].trim_start().starts_with(';') {
                            out.push((format!("mod {name}"), idx + 1));
                        }
                    }
                } else if let Some(rest) = s.strip_prefix("use ") {
                    let path_part = rest.trim_end_matches(';').trim();
                    if path_part.starts_with("crate::")
                        || path_part.starts_with("super::")
                        || path_part.starts_with("self::")
                    {
                        out.push((path_part.to_string(), idx + 1));
                    }
                }
            }
        }
        "TypeScript" | "JavaScript" => {
            for (idx, raw) in text.lines().enumerate() {
                let t = raw.trim();
                if t.starts_with("import ") || t.starts_with("export ") {
                    if let Some(spec) = extract_quoted_after(t, " from ")
                        .or_else(|| extract_quoted_after(t, "import "))
                    {
                        out.push((spec, idx + 1));
                    }
                }
                if let Some(spec) = extract_quoted_after(t, "require(") {
                    out.push((spec, idx + 1));
                }
            }
        }
        "Python" => {
            for (idx, raw) in text.lines().enumerate() {
                let t = raw.trim();
                if let Some(rest) = t.strip_prefix("from ") {
                    if let Some((mod_part, _)) = rest.split_once(" import ") {
                        let m = mod_part.trim();
                        if !m.is_empty() {
                            out.push((m.to_string(), idx + 1));
                        }
                    }
                } else if let Some(rest) = t.strip_prefix("import ") {
                    for part in rest.split(',') {
                        let m = part.trim().split_whitespace().next().unwrap_or("");
                        if !m.is_empty() {
                            out.push((m.to_string(), idx + 1));
                        }
                    }
                }
            }
        }
        "C" | "C++" => {
            for (idx, raw) in text.lines().enumerate() {
                let t = raw.trim();
                if let Some(rest) = t.strip_prefix("#include") {
                    let rest = rest.trim();
                    if let Some(inner) = rest.strip_prefix('"').and_then(|r| r.split('"').next()) {
                        if !inner.is_empty() {
                            out.push((inner.to_string(), idx + 1));
                        }
                    }
                }
            }
        }
        "Go" => {
            let mut in_group = false;
            for (idx, raw) in text.lines().enumerate() {
                let t = raw.trim();
                if t.starts_with("import (") || t == "import(" {
                    in_group = true;
                    continue;
                }
                if in_group {
                    if t.starts_with(')') {
                        in_group = false;
                        continue;
                    }
                    if let Some(q1) = t.find('"') {
                        if let Some(q2) = t[q1 + 1..].find('"') {
                            out.push((t[q1 + 1..q1 + 1 + q2].to_string(), idx + 1));
                        }
                    }
                } else if let Some(rest) = t.strip_prefix("import ") {
                    if let Some(q1) = rest.find('"') {
                        if let Some(q2) = rest[q1 + 1..].find('"') {
                            out.push((rest[q1 + 1..q1 + 1 + q2].to_string(), idx + 1));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn extract_quoted_after(line: &str, needle: &str) -> Option<String> {
    let idx = line.find(needle)?;
    let rest = line[idx + needle.len()..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    let val = &inner[..end];
    if val.is_empty() { None } else { Some(val.to_string()) }
}

fn join_rel(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').collect()
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn resolve_import(
    lang: &str,
    from_path: &str,
    raw: &str,
    all_paths: &HashSet<String>,
    basename_map: &HashMap<String, Vec<String>>,
    rust_roots: &[String],
    go_dir_first: &HashMap<String, String>,
) -> Option<String> {
    let from_dir = from_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    match lang {
        "Rust" => {
            if let Some(mod_name) = raw.strip_prefix("mod ") {
                let stem = from_path.rsplit('/').next().unwrap_or("");
                let base_dir = if stem == "lib.rs" || stem == "main.rs" || stem == "mod.rs" {
                    from_dir.to_string()
                } else {
                    let s = stem.strip_suffix(".rs").unwrap_or(stem);
                    if from_dir.is_empty() {
                        s.to_string()
                    } else {
                        format!("{from_dir}/{s}")
                    }
                };
                for cand in [
                    join_rel(&base_dir, &format!("{mod_name}.rs")),
                    join_rel(&base_dir, &format!("{mod_name}/mod.rs")),
                ] {
                    if all_paths.contains(&cand) {
                        return Some(cand);
                    }
                }
                return None;
            }
            if let Some(rest) = raw.strip_prefix("crate::") {
                let first = rest.split("::").next().unwrap_or("").split('{').next().unwrap_or("").trim();
                let segs: Vec<&str> = rest
                    .split("::")
                    .take_while(|s| !s.contains('{') && !s.contains('*'))
                    .collect();
                for root in rust_roots {
                    if segs.len() >= 2 {
                        let two = format!("{}/{}/{}.rs", root, segs[0], segs[1]);
                        if all_paths.contains(&two) {
                            return Some(two);
                        }
                    }
                    for cand in [
                        format!("{root}/{first}.rs"),
                        format!("{root}/{first}/mod.rs"),
                    ] {
                        if all_paths.contains(&cand) && cand != from_path {
                            return Some(cand);
                        }
                    }
                }
            } else if let Some(rest) = raw.strip_prefix("super::") {
                let parent_dir = from_dir.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                let first = rest.split("::").next().unwrap_or("").trim();
                for cand in [
                    join_rel(parent_dir, &format!("{first}.rs")),
                    join_rel(parent_dir, &format!("{first}/mod.rs")),
                ] {
                    if all_paths.contains(&cand) && cand != from_path {
                        return Some(cand);
                    }
                }
            }
            None
        }
        "TypeScript" | "JavaScript" => {
            if !raw.starts_with('.') {
                return None;
            }
            let base = join_rel(from_dir, raw);
            if all_paths.contains(&base) {
                return Some(base);
            }
            for ext in [
                ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs",
                "/index.ts", "/index.tsx", "/index.js", "/index.jsx",
            ] {
                let cand = format!("{base}{ext}");
                if all_paths.contains(&cand) {
                    return Some(cand);
                }
            }
            None
        }
        "Python" => {
            let dots = raw.bytes().take_while(|b| *b == b'.').count();
            let rest = &raw[dots..];
            let rel_path = rest.replace('.', "/");
            let base = if dots > 0 {
                let mut d = from_dir;
                for _ in 1..dots {
                    d = d.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                }
                join_rel(d, &rel_path)
            } else {
                rel_path
            };
            if base.is_empty() {
                return None;
            }
            for cand in [format!("{base}.py"), format!("{base}/__init__.py")] {
                if all_paths.contains(&cand) && cand != from_path {
                    return Some(cand);
                }
            }
            None
        }
        "C" | "C++" => {
            let same_dir = join_rel(from_dir, raw);
            if all_paths.contains(&same_dir) {
                return Some(same_dir);
            }
            if all_paths.contains(raw) {
                return Some(raw.to_string());
            }
            let base = raw.rsplit('/').next().unwrap_or(raw);
            if let Some(matches) = basename_map.get(base) {
                if matches.len() == 1 {
                    return Some(matches[0].clone());
                }
            }
            None
        }
        "Go" => {
            for (dir, file) in go_dir_first {
                if !dir.is_empty() && (raw == dir || raw.ends_with(&format!("/{dir}"))) {
                    if file != from_path {
                        return Some(file.clone());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

// --------------------------------------------------------- query endpoints

pub fn symbols_json(index: &RepoIndex, q: &str, kind: &str, limit: usize) -> Value {
    let limit = limit.clamp(1, 500);
    let q_low = q.trim().to_ascii_lowercase();
    let kind_low = kind.trim().to_ascii_lowercase();

    let mut matched: Vec<(u8, usize, &SymbolEntry)> = Vec::new();
    for s in &index.symbols {
        if !kind_low.is_empty() && s.kind.to_ascii_lowercase() != kind_low {
            continue;
        }
        if q_low.is_empty() {
            matched.push((0, s.path.len(), s));
        } else {
            let nl = s.name.to_ascii_lowercase();
            let rank = if nl == q_low {
                0
            } else if nl.starts_with(&q_low) {
                1
            } else if nl.contains(&q_low) {
                2
            } else {
                continue;
            };
            matched.push((rank, s.path.len(), s));
        }
    }

    if !q_low.is_empty() {
        matched.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.path.cmp(&b.2.path))
                .then_with(|| a.2.line.cmp(&b.2.line))
        });
    } else {
        matched.sort_by(|a, b| a.2.path.cmp(&b.2.path).then_with(|| a.2.line.cmp(&b.2.line)));
    }

    let total = matched.len();
    let truncated = total > limit;
    let items: Vec<Value> = matched
        .into_iter()
        .take(limit)
        .map(|(_, _, s)| {
            json!({
                "name": s.name,
                "kind": s.kind,
                "path": s.path,
                "line": s.line,
                "lang": s.lang,
                "container": s.container,
            })
        })
        .collect();

    json!({
        "commit": index.commit,
        "symbols": items,
        "total": total,
        "indexed_files": index.indexed_files,
        "truncated": truncated,
    })
}

pub fn outline_json(index: &RepoIndex, path: &str) -> ApiResult<Value> {
    let path = normalize_rel_path(path)?;
    let lang = index
        .files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.lang.clone())
        .or_else(|| detect_lang(&path).map(|(l, _)| l.to_string()))
        .unwrap_or_default();
    let mut syms: Vec<&SymbolEntry> = index.symbols.iter().filter(|s| s.path == path).collect();
    syms.sort_by_key(|s| s.line);
    let items: Vec<Value> = syms
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "kind": s.kind,
                "line": s.line,
                "depth": s.depth,
                "container": s.container,
            })
        })
        .collect();
    Ok(json!({
        "commit": index.commit,
        "path": path,
        "lang": lang,
        "symbols": items,
    }))
}

pub fn definition_json(index: &RepoIndex, name: &str, from_path: &str) -> Value {
    let name = name.trim();
    let from_dir = from_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let from_lang = detect_lang(from_path).map(|(l, _)| l).unwrap_or("");

    let mut defs: Vec<(u8, &SymbolEntry)> = index
        .symbols
        .iter()
        .filter(|s| s.name == name)
        .map(|s| {
            let s_dir = s.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let rank = if !from_path.is_empty() && s.path == from_path {
                0
            } else if !from_path.is_empty() && s_dir == from_dir {
                1
            } else if !from_lang.is_empty() && s.lang == from_lang {
                2
            } else {
                3
            };
            (rank, s)
        })
        .collect();
    defs.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.path.cmp(&b.1.path))
            .then_with(|| a.1.line.cmp(&b.1.line))
    });
    let items: Vec<Value> = defs
        .into_iter()
        .take(50)
        .map(|(_, s)| {
            json!({
                "name": s.name,
                "kind": s.kind,
                "path": s.path,
                "line": s.line,
                "lang": s.lang,
                "preview": s.preview,
            })
        })
        .collect();
    json!({
        "commit": index.commit,
        "name": name,
        "definitions": items,
    })
}

pub async fn references_json(
    git_bin: &str,
    bare: &Path,
    index: &RepoIndex,
    name: &str,
    limit: usize,
) -> ApiResult<Value> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("INVALID_QUERY", "name must not be empty"));
    }
    let limit = limit.clamp(1, 1000);
    let def_locs: HashSet<(&str, usize)> = index
        .symbols
        .iter()
        .filter(|s| s.name == name)
        .map(|s| (s.path.as_str(), s.line))
        .collect();

    let out = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            bare.to_string_lossy().to_string(),
            "grep".to_string(),
            "-n".to_string(),
            "-I".to_string(),
            "-z".to_string(),
            "-w".to_string(),
            "-F".to_string(),
            "-e".to_string(),
            name.to_string(),
            index.commit.clone(),
        ],
        8 * 1024 * 1024,
        30,
    )
    .await?;

    let mut results = Vec::new();
    let mut total = 0usize;
    let mut truncated = out.truncated;
    for line in out.stdout.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        // Format with -z: <commit>:<path>\0<lineno>\0<text>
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
        if results.len() < limit {
            let text: String = String::from_utf8_lossy(txt_b).chars().take(400).collect();
            let is_def = def_locs.contains(&(path.as_str(), line_no));
            results.push(json!({
                "path": path,
                "line": line_no,
                "text": text,
                "is_definition": is_def,
            }));
        } else {
            truncated = true;
        }
    }

    Ok(json!({
        "commit": index.commit,
        "name": name,
        "results": results,
        "total": total,
        "truncated": truncated,
    }))
}

pub fn deps_json(index: &RepoIndex, path: &str) -> ApiResult<Value> {
    let path = normalize_rel_path(path)?;
    let imports: Vec<Value> = index
        .files
        .iter()
        .find(|f| f.path == path)
        .map(|f| {
            f.imports
                .iter()
                .map(|e| json!({ "raw": e.raw, "line": e.line, "target": e.target }))
                .collect()
        })
        .unwrap_or_default();

    let mut imported_by: Vec<Value> = Vec::new();
    for f in &index.files {
        if f.path == path {
            continue;
        }
        for e in &f.imports {
            if e.target.as_deref() == Some(path.as_str()) {
                imported_by.push(json!({ "path": f.path, "line": e.line }));
                break;
            }
        }
    }
    imported_by.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));

    Ok(json!({
        "commit": index.commit,
        "path": path,
        "imports": imports,
        "imported_by": imported_by,
    }))
}

pub fn graph_json(index: &RepoIndex, prefix: &str) -> Value {
    let prefix = prefix.trim().trim_matches('/');
    let mut edges_raw: Vec<(&str, &str)> = Vec::new();
    let mut degree: HashMap<&str, usize> = HashMap::new();
    let mut allowed: HashSet<&str> = HashSet::new();

    for f in &index.files {
        if !prefix.is_empty()
            && f.path != prefix
            && !f.path.starts_with(&format!("{prefix}/"))
        {
            continue;
        }
        allowed.insert(f.path.as_str());
    }

    let mut seen_edges: HashSet<(&str, &str)> = HashSet::new();
    for f in &index.files {
        if !allowed.contains(f.path.as_str()) {
            continue;
        }
        for e in &f.imports {
            if let Some(t) = e.target.as_deref() {
                if t != f.path && allowed.contains(t) && seen_edges.insert((f.path.as_str(), t)) {
                    edges_raw.push((f.path.as_str(), t));
                    *degree.entry(f.path.as_str()).or_insert(0) += 1;
                    *degree.entry(t).or_insert(0) += 1;
                }
            }
        }
    }

    let mut candidates: Vec<&FileEntry> = index
        .files
        .iter()
        .filter(|f| allowed.contains(f.path.as_str()))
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
    let kept: HashSet<&str> = candidates
        .iter()
        .take(MAX_NODES)
        .map(|f| f.path.as_str())
        .collect();

    let nodes: Vec<Value> = candidates
        .into_iter()
        .take(MAX_NODES)
        .map(|f| {
            json!({
                "id": f.path,
                "lang": f.lang,
                "lines": f.lines,
                "symbols": f.symbol_count,
            })
        })
        .collect();

    let edges: Vec<Value> = edges_raw
        .into_iter()
        .filter(|(a, b)| kept.contains(a) && kept.contains(b))
        .map(|(a, b)| json!({ "from": a, "to": b }))
        .collect();

    json!({
        "commit": index.commit,
        "nodes": nodes,
        "edges": edges,
        "truncated": truncated,
    })
}

pub async fn related_json(
    git_bin: &str,
    bare: &Path,
    sha: &str,
    path: &str,
) -> ApiResult<Value> {
    let path = normalize_rel_path(path)?;
    if path.is_empty() {
        return Err(ApiError::bad_path("path required"));
    }
    let ls = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            bare.to_string_lossy().to_string(),
            "ls-tree".to_string(),
            "-r".to_string(),
            "--name-only".to_string(),
            "-z".to_string(),
            sha.to_string(),
        ],
        16 * 1024 * 1024,
        30,
    )
    .await?;
    let existing: HashSet<String> = ls
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect();

    let log = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            bare.to_string_lossy().to_string(),
            "log".to_string(),
            "-n300".to_string(),
            "--format=format:__COMMIT__".to_string(),
            "--name-only".to_string(),
            "--full-diff".to_string(),
            sha.to_string(),
            "--".to_string(),
            path.clone(),
        ],
        8 * 1024 * 1024,
        30,
    )
    .await?;

    let mut commits_touching = 0usize;
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut seen_in_commit: HashSet<String> = HashSet::new();

    for line in String::from_utf8_lossy(&log.stdout).lines() {
        let l = line.trim();
        if l == "__COMMIT__" {
            commits_touching += 1;
            seen_in_commit.clear();
            continue;
        }
        if l.is_empty() || l == path || !existing.contains(l) {
            continue;
        }
        if seen_in_commit.insert(l.to_string()) {
            *counts.entry(l.to_string()).or_insert(0) += 1;
        }
    }

    let mut items: Vec<(String, usize)> = counts.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let related: Vec<Value> = items
        .into_iter()
        .take(15)
        .map(|(p, c)| {
            let ratio = if commits_touching > 0 {
                ((c as f64 / commits_touching as f64) * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            json!({ "path": p, "count": c, "ratio": ratio })
        })
        .collect();

    Ok(json!({
        "commit": sha,
        "path": path,
        "commits_touching": commits_touching,
        "related": related,
    }))
}

pub async fn stats_json(
    git_bin: &str,
    bare: &Path,
    index: &RepoIndex,
) -> ApiResult<Value> {
    let sha = &index.commit;
    let gd = bare.to_string_lossy().to_string();

    let count_out = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            gd.clone(),
            "rev-list".to_string(),
            "--count".to_string(),
            sha.clone(),
        ],
        1024,
        30,
    )
    .await?;
    let commit_count: u64 = String::from_utf8_lossy(&count_out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);

    // Contributors (top 50)
    let contrib_out = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            gd.clone(),
            "shortlog".to_string(),
            "-sne".to_string(),
            sha.clone(),
        ],
        2 * 1024 * 1024,
        30,
    )
    .await?;
    let mut contributors = Vec::new();
    for line in String::from_utf8_lossy(&contrib_out.stdout).lines().take(50) {
        let t = line.trim();
        let Some((cnt_s, rest)) = t.split_once('\t') else {
            continue;
        };
        let commits: u64 = cnt_s.trim().parse().unwrap_or(0);
        let (name, email) = if let Some(lt) = rest.rfind('<') {
            (
                rest[..lt].trim().to_string(),
                rest[lt + 1..].trim_end_matches('>').trim().to_string(),
            )
        } else {
            (rest.trim().to_string(), String::new())
        };
        contributors.push(json!({ "name": name, "email": email, "commits": commits }));
    }

    // Activity over last 365 days (UTC dates)
    let since_day = (chrono::Utc::now() - chrono::Duration::days(365))
        .format("%Y-%m-%d")
        .to_string();
    let act_out = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            gd.clone(),
            "log".to_string(),
            format!("--since={since_day}"),
            "--date=format-local:%Y-%m-%d".to_string(),
            "--format=%cd".to_string(),
            sha.clone(),
        ],
        4 * 1024 * 1024,
        30,
    )
    .await?;
    let mut day_counts: BTreeMap<String, u64> = BTreeMap::new();
    for line in String::from_utf8_lossy(&act_out.stdout).lines() {
        let d = line.trim();
        if d.len() == 10 {
            *day_counts.entry(d.to_string()).or_insert(0) += 1;
        }
    }
    let activity: Vec<Value> = day_counts
        .into_iter()
        .map(|(date, commits)| json!({ "date": date, "commits": commits }))
        .collect();

    // Hotspots (top 20 most-changed paths over last 500 commits)
    let hot_out = exec_raw(
        git_bin,
        &[
            "--git-dir".to_string(),
            gd,
            "log".to_string(),
            "-n500".to_string(),
            "--format=".to_string(),
            "--name-only".to_string(),
            sha.clone(),
        ],
        8 * 1024 * 1024,
        30,
    )
    .await?;
    let mut hot_counts: HashMap<String, u64> = HashMap::new();
    for line in String::from_utf8_lossy(&hot_out.stdout).lines() {
        let p = line.trim();
        if !p.is_empty() {
            *hot_counts.entry(p.to_string()).or_insert(0) += 1;
        }
    }
    let mut hot_vec: Vec<(String, u64)> = hot_counts.into_iter().collect();
    hot_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let hotspots: Vec<Value> = hot_vec
        .into_iter()
        .take(20)
        .map(|(path, commits)| json!({ "path": path, "commits": commits }))
        .collect();

    Ok(json!({
        "commit": sha,
        "commit_count": commit_count,
        "languages": index.languages,
        "total_bytes": index.total_bytes,
        "total_files": index.total_files,
        "contributors": contributors,
        "activity": activity,
        "hotspots": hotspots,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_symbols_and_imports() {
        let src = r#"
mod helper;
use crate::store::Store;

pub struct App {
    pub x: i32,
}

impl App {
    pub async fn run(&self) -> Result<(), ()> {
        Ok(())
    }
}

pub fn standalone() {}
"#;
        let syms = extract_symbols("src/lib.rs", "Rust", src);
        let names: Vec<(&str, &str)> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert!(names.contains(&("App", "struct")));
        assert!(names.contains(&("App", "impl")));
        assert!(names.contains(&("run", "method")));
        assert!(names.contains(&("standalone", "function")));
        let run_sym = syms.iter().find(|s| s.name == "run").unwrap();
        assert_eq!(run_sym.container.as_deref(), Some("App"));

        let imps = extract_imports("Rust", src);
        assert_eq!(imps.len(), 2);
        assert_eq!(imps[0].0, "mod helper");
        assert_eq!(imps[1].0, "crate::store::Store");
    }

    #[test]
    fn resolves_rust_and_ts_imports() {
        let mut all = HashSet::new();
        all.insert("src/lib.rs".to_string());
        all.insert("src/helper.rs".to_string());
        all.insert("src/store.rs".to_string());
        all.insert("web/app.ts".to_string());
        all.insert("web/utils/fmt.ts".to_string());

        let roots = vec!["src".to_string()];
        let bm = HashMap::new();
        let gd = HashMap::new();

        assert_eq!(
            resolve_import("Rust", "src/lib.rs", "mod helper", &all, &bm, &roots, &gd).as_deref(),
            Some("src/helper.rs")
        );
        assert_eq!(
            resolve_import("Rust", "src/lib.rs", "crate::store::Store", &all, &bm, &roots, &gd).as_deref(),
            Some("src/store.rs")
        );
        assert_eq!(
            resolve_import("TypeScript", "web/app.ts", "./utils/fmt", &all, &bm, &roots, &gd).as_deref(),
            Some("web/utils/fmt.ts")
        );
    }

    #[test]
    fn extracts_python_and_markdown() {
        let py = "class Foo:\n    def bar(self):\n        pass\ndef top():\n    pass\n";
        let syms = extract_symbols("a.py", "Python", py);
        assert_eq!(syms.len(), 3);
        assert_eq!(syms[1].kind, "method");
        assert_eq!(syms[1].container.as_deref(), Some("Foo"));
        assert_eq!(syms[2].kind, "function");

        let md = "# Title\n```sh\n# not heading\n```\n## Section\n";
        let msyms = extract_symbols("README.md", "Markdown", md);
        assert_eq!(msyms.len(), 2);
        assert_eq!(msyms[0].name, "Title");
        assert_eq!(msyms[1].name, "Section");
    }
}
