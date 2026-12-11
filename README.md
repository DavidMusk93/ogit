# ogit

Git hosting **over [ostore](https://github.com/DavidMusk93/ostore)** — bare
repositories stored as ordinary ostore objects, served over Git Smart HTTP,
with a web UI for browsing, uploading and maintenance.

```text
git clone / push (Smart HTTP v0 + v2)
        │
        ▼
┌──────────────────────────── ogit (Rust, axum) ───────────────────────────┐
│  auth        public repos: anonymous read · private/writes: token        │
│  protocol    official `git http-backend` CGI on the materialized repo    │
│  browsing    plumbing: ls-tree / cat-file / log / diff-tree              │
│  web upload  temp worktree → commit → local receive-pack → sync-out      │
│  sync        per-repo lock · sha256 manifest · objects→refs→HEAD order   │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ ostore HTTP API (scoped rw token, git/ only)
                                   ▼
                    ostore objects:  git/<name>.git/**          (bare repo)
                                     git/<name>.meta.json       (visibility…)
                                   │
                                   ▼
                    ostore root (+ optional cluster replication to followers)
```

Why this shape:

- **ostore stays a dumb, durable substrate.** Repos are just objects: ostore
  gives atomic writes, checksums, events, and (if you enable replication for
  the `git` prefix) multi-node copies — no second database to back up.
- **Git keeps being Git.** Smart HTTP is delegated to `git http-backend`, so
  protocol v0/v2 negotiation, sideband, thin packs on push, and large-repo
  behavior are exactly what `git` itself does. Nothing is reimplemented.
- **Pushes are durable before they are acknowledged.** On `git-receive-pack`,
  ogit runs `git gc` and syncs objects→refs→HEAD back to ostore *before*
  responding, so a successful push response means the new refs are in ostore.

## Quickstart

You need: Rust (to build), `git`, and a running
[ostore](https://github.com/DavidMusk93/ostore).

```bash
cargo build --release

# 1) Mint a least-privilege ostore token for ogit (rw on the git/ prefix):
TOKEN=$(curl -s -X POST -H "Authorization: Bearer $OSTORE_ROOT_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"label":"ogit","perm":"rw","prefixes":["git"]}' \
  http://127.0.0.1:8781/api/tokens | jq -r .token)

# 2) Run ogit:
OSTORE_URL=http://127.0.0.1:8781 OSTORE_TOKEN=$TOKEN \
OGIT_TOKEN='pick-a-secret-for-git-users' \
OGIT_CACHE=$PWD/cache ./target/release/ogit

# 3) Create a repo and push to it:
curl -X POST -H "Authorization: Bearer pick-a-secret-for-git-users" \
  -H 'Content-Type: application/json' \
  -d '{"name":"hello","visibility":"public","init_readme":true}' \
  http://127.0.0.1:8783/git/api/repos

git clone http://127.0.0.1:8783/git/hello.git
cd hello && echo hi > hi.txt && git add . && git commit -m hi
git push "http://ogit:pick-a-secret-for-git-users@127.0.0.1:8783/git/hello.git" main
```

Web UI: `http://127.0.0.1:8783/git/` — repo list, code/commit browsing,
web upload (files become a commit), import mirror from a URL, gc, rename,
visibility and delete.

## Configuration

All configuration is via environment variables (see
[`deploy/ogit.env.example`](deploy/ogit.env.example)):

| Var | Default | Meaning |
|---|---|---|
| `OSTORE_TOKEN` | *(required)* | ogit’s server-side credential for ostore. Use a scoped `rw` token for the `git` prefix. |
| `OGIT_TOKEN` | = `OSTORE_TOKEN` | User-facing token: required for writes and private reads. Keep distinct from ostore tokens. |
| `OSTORE_URL` | `http://127.0.0.1:8781` | ostore base URL. |
| `OSTORE_PREFIX` | `git` | Prefix inside the ostore root for repos + meta. |
| `OGIT_HOST` / `OGIT_PORT` | `127.0.0.1` / `8783` | Bind address. |
| `OGIT_BASE_PATH` | `/git` | Mount point (`""` = server root). Clone URLs become `<host><base>/<name>.git`. |
| `OGIT_CACHE` | `./cache` | Local materialized bare repos, manifests, CGI temp files. **Cache only — ostore is authoritative.** The cache can be deleted and rebuilt by syncing in. |
| `OGIT_IMPORT_ALLOW_PRIVATE` | off | Allow importing mirrors from LAN/loopback hosts. |
| `GIT_BIN` | `git` | Git binary. |
| `OGIT_UPLOAD_AUTHOR_NAME/EMAIL` | `ogit web upload` / `upload@ogit.local` | Default author for web-upload commits. |

Deploy with systemd ([`deploy/ogit.service`](deploy/ogit.service)) behind any
reverse proxy / tunnel that forwards `<base>/` to ogit untouched (Smart HTTP
needs POST bodies and the `Git-Protocol` header passed through).

## Auth model

- **Public repos**: anonymous clone/browse. Push always requires the token.
- **Private repos**: token required for clone/browse (HTTP Basic password or
  Bearer). Anonymous requests get `401` with `WWW-Authenticate: Basic`, so
  `git clone https://ogit:<token>@host/git/repo.git` just works.
- The ostore token ogit itself uses never leaves the server; clients only
  ever see the ogit token. Recommended: scope ogit’s ostore token `rw` on
  `git/` so even a full ogit compromise cannot touch other ostore data.

## API

JSON, errors shaped `{"error", "code"}` like ostore. Full list at
`GET /api/help`.

| Method | Path | Description |
|---|---|---|
| GET | `/api/repos` | List repos (private hidden unless authed) |
| POST | `/api/repos` | Create `{name, description?, visibility?, default_branch?, init_readme?}` |
| GET/PATCH/DELETE | `/api/repos/{name}` | Detail / update `{description, visibility}` / delete |
| POST | `/api/repos/{name}/rename` | `{new_name}` |
| GET | `/api/repos/{name}/tree?ref=&path=` | Directory listing |
| GET | `/api/repos/{name}/blob?ref=&path=` | File preview (text ≤4 MiB, binary flagged) |
| GET | `/api/repos/{name}/raw?ref=&path=` | Raw blob stream |
| GET | `/api/repos/{name}/commits?ref=&limit=&skip=` | Commit list |
| GET | `/api/repos/{name}/commits/{sha}` | Commit detail + stat + patch |
| GET | `/api/repos/{name}/branches` | Branches/tags/default |
| POST | `/api/repos/{name}/upload` | Multipart: `files[]`, `path?`, `branch?`, `message?`, `author_*?`, `remove?` → one commit |
| POST | `/api/repos/{name}/gc` | `git gc` + sync back |
| POST | `/api/import` | `{url, name?, visibility?, description?}` mirror-clone into ostore |
| GET/POST | `/{name}.git/*` | Git Smart HTTP (and dumb HTTP) via `git http-backend` |

## How sync works

```text
sync_in (before any op, under per-repo lock)
  ostore list (recursive, sha256)  vs  local manifest (size+mtime fast path)
  → download changed/new files (tmp+rename), delete local-only files,
    ensure skeleton dirs (refs/, objects/, …) exist

sync_out (after mutations; for push: before responding)
  local walk vs remote list → PUT changed/new files in order
  objects/**, info/**  →  refs/**, packed-refs  →  HEAD, config
  → DELETE remote-only files
```

Commit-point property: a concurrent reader syncing in sees either the old
refs (with some extra unreferenced objects — harmless) or the new refs with
all objects already present. ogit is a **single instance** per ostore prefix:
per-repo locks are in-process, so run exactly one ogit per prefix (the same
single-instance discipline ostore itself uses).

## Known limits (honest list)

- CGI/module responses are spooled to temp files (request bodies stream in;
  responses stream back from disk after `http-backend` finishes). Enormous
  single-request packs are therefore latency- rather than memory-bound, but
  extremely large clones still spool on local disk first.
- Every operation syncs first; the manifest fast path makes unchanged repos
  cheap, but a cold cache downloads the whole bare repo once.
- Web upload flattens file names to basenames (browser `webkitRelativePath`
  collapsing is not preserved); use `git push` for exact tree uploads.
- Import URL validation blocks private/loopback hosts and embedded
  credentials (SSRF hygiene), unless `OGIT_IMPORT_ALLOW_PRIVATE=1`. It does
  not resolve-and-pin DNS, so a hostile DNS rebinding target is out of scope.
- No LFS, no SSH transport, no PRs/issues — by design; ogit is a storage-first
  Git host, not a forge. (Pair the bare repos with ostore backup/replication
  for durability; that part is ostore’s job.)

## Development

```bash
cargo test            # unit tests (validation, CGI parsing, sync ordering)
cargo build           # debug build for tests/e2e.sh
bash tests/e2e.sh     # full e2e: real ostore + ogit + git clone/push (v0+v2),
                      # auth, web upload, import, gc, rename, delete
                      # expects ../ostore build or $OSTORE_BIN, jq, curl, git
```

## License

MIT — see [LICENSE](LICENSE).
