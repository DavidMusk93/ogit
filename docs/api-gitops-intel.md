# ogit API — Git operations & code intelligence (v0.2 contract)

All endpoints live under `{base}/api/repos/{name}/…` (base = `/ogit` in prod).
Read endpoints: same gate as `tree`/`blob` (`readable_meta` → `lock_repo` →
`sync_in`). Write endpoints: `require_auth` → `lock_repo` → `sync_in` →
mutate bare repo with **plumbing only** (no temp worktree) → `sync_out` →
`meta.touch()` + `put_meta`. Errors use the existing `{"error","code"}` shape.

New error codes (FE maps them to Chinese):

| code | status | when |
|---|---|---|
| `BRANCH_EXISTS` | 409 | create branch that exists |
| `TAG_EXISTS` | 409 | create tag that exists |
| `PROTECTED_BRANCH` | 400 | delete the default branch |
| `MERGE_CONFLICT` | 409 | merge would conflict (body also has `conflicts: [path]`) |
| `NOT_FAST_FORWARD` | 409 | `strategy=ff` but head is not a descendant of base |
| `STALE_FILE` | 409 | `PUT /contents` with `base_oid` that no longer matches |
| `INVALID_REF` | 400 | (existing) bad ref name |

## Refs & history (read)

### `GET /branches` (extended, also embedded in `GET /repos/{name}`)
Each branch: `{name, sha, short, date, subject, author, ahead, behind, is_default}`
where ahead/behind are vs the default branch (`rev-list --left-right --count`),
computed for at most the first 100 branches (else `null`).
Each tag: `{name, sha, short, date, subject, annotated, message}` (`sha` = peeled commit).

### `GET /commits?ref=&path=&q=&author=&limit=&skip=`
Extends existing. `path` → `-- <path>` (file history); `q` → `--grep=<q> -i
--fixed-strings`; `author` → `--author=<a>`. Records gain `parents: [sha]`.
Response gains `has_more: bool` (fetch limit+1).

### `GET /commits/{sha}` (extended)
Adds `files: [{path, old_path|null, status: "A"|"M"|"D"|"R"|"C"|"T", additions|null, deletions|null, binary}]`
(`diff-tree -r -M --root --numstat` + `--name-status`, first parent).

### `GET /blame?ref=&path=`
`git blame --porcelain`. Response:
```json
{"commit":"<sha>","path":"src/a.rs",
 "hunks":[{"sha":"<40>","start":1,"count":3}],
 "commits":{"<40>":{"short":"abc1234","author":"A","email":"a@x","date":"<iso>","subject":"…"}}}
```
`start` is the 1-based line in the final file; hunks are contiguous & ordered.

### `GET /compare?base=&head=`
Three-dot semantics. Response:
```json
{"base":"main","head":"feat","base_sha":"…","head_sha":"…","merge_base":"…",
 "ahead":3,"behind":1,
 "commits":[<log records base..head, newest first, max 250>],
 "files":[<same shape as commit files>],
 "patch":"<unified diff merge_base..head_sha>","patch_truncated":false,
 "mergeable":true,"conflicts":[]}
```
`mergeable` from `git merge-tree --write-tree --name-only --no-messages base head`
(exit 0 → true, exit 1 → false + conflicts list). `ahead`/`behind` = head vs base.

### `GET /resolve?rev=`
`{"rev":"main","sha":"<40>","kind":"branch"|"tag"|"commit"}` — used for permalinks.

### `GET /files?ref=`
`{"commit":"…","files":["a/b.rs", …],"truncated":false}` — `ls-tree -r --name-only -z`, cap 50 000.

### `GET /archive?ref=&format=zip|tar.gz`
Streams `git archive`; `Content-Disposition: attachment; filename="<repo>-<ref>.<ext>"`
(ref sanitized: `/` → `-`).

### `GET /search?ref=&q=&regex=0|1&case=0|1&path=`
`git grep -n -I -z` (`-F` unless regex=1, `-i` unless case=1, optional pathspec).
Response: `{"commit","query","results":[{"path","matches":[{"line":12,"text":"…"}]}],"total":N,"truncated":bool}`
caps: 1000 matches total, 200 per file, text truncated to 400 chars. Empty q → 400.

### `GET /stats?ref=` (insights; cached per commit sha)
```json
{"commit":"…","commit_count":123,
 "languages":[{"name":"Rust","bytes":1234,"files":10,"color":"#DEA584"}],
 "total_bytes":…,"total_files":…,
 "contributors":[{"name":"A","email":"a@x","commits":10}],
 "activity":[{"date":"2026-12-01","commits":3}],
 "hotspots":[{"path":"src/routes.rs","commits":17}]}
```
activity = commit counts per day over the last 365 days of history reachable from ref
(dates in UTC, only days with ≥1 commit); hotspots = top 20 most-changed paths over the
last 500 commits; contributors top 50 via `shortlog -sne`.

## Code intelligence (read; index cached per commit sha)

Index built once per `(repo, commit)` under `{cache_root}/.analysis/<repo>/<sha>.json`:
every blob ≤ 512 KiB with a recognized language extension (cap 20 000 files / 96 MiB total),
read via one `git cat-file --batch`. Regex/heuristic extractors (no external deps) for:
Rust, Go, Python, JavaScript/TypeScript (+jsx/tsx/mjs/cjs), C/C++ headers, Java, Kotlin,
C#, Swift, Ruby, PHP, Shell, Lua, Scala, plus Markdown headings (kind `heading`).
Kinds: `function|method|struct|class|enum|trait|interface|type|const|var|module|macro|impl|heading|field`.

### `GET /symbols?ref=&q=&kind=&limit=`
`{"commit","symbols":[{"name","kind","path","line","lang","container"|null}],"total","indexed_files","truncated"}`
Case-insensitive match on name; rank exact > prefix > substring, then shorter path. limit default 50, max 500.
Empty q returns the first `limit` symbols ordered by path/line.

### `GET /outline?ref=&path=`
`{"commit","path","lang","symbols":[{"name","kind","line","depth","container"}]}` ordered by line.

### `GET /definition?ref=&name=&path=`
`{"commit","name","definitions":[{"name","kind","path","line","lang","preview"}]}`
Exact (case-sensitive) name matches; ordering: same file, same directory, same language, others. `preview` = the defining line trimmed (≤200 chars). Max 50.

### `GET /references?ref=&name=&limit=`
`git grep -n -I -z -w -F -e <name>`; `{"commit","name","results":[{"path","line","text","is_definition"}],"total","truncated"}`
default limit 200, max 1000. `is_definition` true when (path,line) is in the symbol index.

### `GET /deps?ref=&path=`
File-level dependency edges resolved to repo paths:
`{"commit","path","imports":[{"raw":"crate::gitx","line":22,"target":"src/gitx.rs"|null}],"imported_by":[{"path":"src/lib.rs","line":5}]}`
Resolution rules (best-effort): Rust `mod x;` / `use crate::a::b` → `src/a.rs|src/a/mod.rs` relative to crate root
(`src/lib.rs`/`src/main.rs` dir); JS/TS relative imports (`./x` → x.ts/.tsx/.js/.jsx/.mjs/index.*);
Python `from .a import b` / `import pkg.mod` → `pkg/mod.py|pkg/mod/__init__.py`; C/C++ `#include "x.h"` (same dir, then repo-wide unique basename);
Go imports whose path ends with a directory inside the repo (match by suffix) → that directory's first `.go` file.

### `GET /graph?ref=&prefix=`
`{"commit","nodes":[{"id":"src/a.rs","lang":"Rust","lines":120,"symbols":8}],"edges":[{"from":"src/lib.rs","to":"src/a.rs"}],"truncated"}`
Only resolved edges; nodes limited to 400 (most connected first), optionally filtered by path prefix.

### `GET /related?ref=&path=`
Co-change analysis over the last 300 commits touching `path` (`log --full-diff --name-only -- path`):
`{"commit","path","commits_touching":N,"related":[{"path","count","ratio"}]}` top 15, ratio = count / commits_touching.
Paths that no longer exist at ref are dropped.

## Git operations (write, auth required)

All commits use author `{author_name, author_email}` from the body (validated with the
existing `validate_author`), falling back to `OGIT_UPLOAD_AUTHOR_*`; committer = same.

| Method & path | Body | Result |
|---|---|---|
| `POST /branches` | `{"name","from":"<ref, default=default branch>"}` | 201 `{"name","sha"}` |
| `DELETE /branches/{*branch}` | — | `{"deleted":"<name>"}`; default branch → `PROTECTED_BRANCH` |
| `POST /tags` | `{"name","target":"<ref>","message":"<optional; annotated if non-empty>"}` | 201 `{"name","sha"}` |
| `DELETE /tags/{*tag}` | — | `{"deleted":"<name>"}` |
| `PATCH /repos/{name}` | adds `"default_branch"` | sets `HEAD` symbolic-ref (branch must exist) and meta |
| `PUT /contents` | `{"branch","path","content","message","author_name","author_email","base_oid"?,"new_branch"?}` | `{"commit","branch","path","oid"}` |
| `DELETE /contents` | `{"branch","path","message","author_name","author_email"}` | `{"commit","branch","path"}` (directories removed recursively) |
| `POST /merge` | `{"base","head","strategy":"merge"\|"ff"\|"squash","message"?,"author_name"?,"author_email"?,"delete_head"?:bool}` | `{"commit","base","fast_forward":bool}` |

`PUT /contents` details: content is UTF-8 text; creates the file if missing (mode 100644),
preserves the existing mode otherwise. If `new_branch` is set, the commit's parent is the tip of
`branch` and the result is written to the new branch (`BRANCH_EXISTS` if it exists). `base_oid`
(blob oid the client edited) mismatching the current blob → `STALE_FILE`. Implementation:
`hash-object -w --stdin` → temp `GIT_INDEX_FILE` `read-tree <parent>` → `update-index --add --cacheinfo`
→ `write-tree` → `commit-tree` → `update-ref refs/heads/<b> <new> <old>` (CAS).
`merge`: if head already contained in base → 409 `NOTHING_TO_MERGE`; if base is an ancestor of
head → fast-forward (`update-ref` CAS) for `merge`/`ff`; otherwise `ff` → `NOT_FAST_FORWARD`,
`merge` → `merge-tree --write-tree` + `commit-tree -p base -p head` (message default
`Merge branch '<head>' into <base>`), `squash` → single-parent commit. Conflicts → `MERGE_CONFLICT`.
