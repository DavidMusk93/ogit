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
OGIT_CACHE=$PWD/cache OGIT_TOTP_SECRET_FILE=$PWD/totp.secret ./target/release/ogit
# then enroll OTP: ./target/release/ogit otp show   (prints secret + otpauth URI)

# 3) Create a repo and push to it:
TOKEN=$(curl -s -X POST -H 'Content-Type: application/json' -d '{"code":"123456"}' http://127.0.0.1:8783/ogit/api/auth/login | jq -r .token)
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"hello","visibility":"public","init_readme":true}' \
  http://127.0.0.1:8783/ogit/api/repos

git clone http://127.0.0.1:8783/ogit/hello.git
cd hello && echo hi > hi.txt && git add . && git commit -m hi
git push "http://ogit:$TOKEN@127.0.0.1:8783/ogit/hello.git" main
```

Web UI: `http://127.0.0.1:8783/ogit/` — repo list, code/commit browsing,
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
| `OSTORE_PREFIX` | `git` | Prefix inside the ostore root for repos + meta. Internal storage prefix — deliberately unchanged when the public mount moved `/git` → `/ogit`, so existing ostore objects need no migration. |
| `OGIT_HOST` / `OGIT_PORT` | `127.0.0.1` / `8783` | Bind address. |
| `OGIT_BASE_PATH` | `/ogit` | Mount point (`""` = server root). Clone URLs become `<host><base>/<name>.git`. |
| `OGIT_CACHE` | `./cache` | Local materialized bare repos, manifests, CGI temp files. **Cache only — ostore is authoritative.** The cache can be deleted and rebuilt by syncing in. |
| `OGIT_IMPORT_ALLOW_PRIVATE` | off | Allow importing mirrors from LAN/loopback hosts. |
| `OGIT_AUTO_GC_MAX_BYTES` | 512 MiB | Post-push `git gc` runs only at/below this bare-repo size; larger repos get cheap `prune-packed` so pushed packs sync incrementally instead of being re-packed and re-uploaded whole. |
| `OGIT_TOTP_SECRET_FILE` | `<cache>/../totp.secret` | Server-side TOTP secret file (0600). Enroll/rotate with `ogit otp init` **on the server**; never served over HTTP. |
| `OGIT_DISABLE_STATIC_TOKEN` | off | When `1`, the static `OGIT_TOKEN` is rejected entirely — OTP sessions are the only client credential. |
| `GIT_BIN` | `git` | Git binary. |
| `OGIT_UPLOAD_AUTHOR_NAME/EMAIL` | `ogit web upload` / `upload@ogit.local` | Default author for web-upload commits. |

Deploy with systemd ([`deploy/ogit.service`](deploy/ogit.service)) behind any
reverse proxy / tunnel that forwards `<base>/` to ogit untouched (Smart HTTP
needs POST bodies and the `Git-Protocol` header passed through).

## Auth model

**Primary credential: Authenticator OTP (TOTP, RFC 6238).**

```text
authenticator app ──6-digit code──► POST /api/auth/login
                                      │  replay-protected (each time step
                                      │  usable once) + rate-limited
                                      │  (5 failures / 5 min / IP)
                                      ▼
                              session token (256-bit CSPRNG, 14 days)
                              server stores only SHA-256(token), 0600
                                      │
              ┌───────────────────────┼────────────────────────┐
              ▼                       ▼                        ▼
        FE (Bearer/cookie)     git clone/push (-Basic)    API clients
                               ogit:<session>@host
```

- **Public repos**: anonymous clone/browse. Push always requires auth.
- **Private repos**: auth required for clone/browse. Anonymous requests get
  `401` + `WWW-Authenticate: Basic`, so
  `git clone https://ogit:<session>@host/ogit/repo.git` just works.
- **Enrollment** (server operator only): `ogit otp init` generates the
  secret into the 0600 secret file and prints the base32 secret + otpauth
  URI to enroll in Google Authenticator / Apple Passwords / 1Password.
  Rotation revokes all sessions. The secret is **never** exposed over HTTP.
- **Static token** (`OGIT_TOKEN`): legacy/break-glass only. Set
  `OGIT_DISABLE_STATIC_TOKEN=1` once OTP is enrolled to reject it entirely —
  a leaked static token then grants nothing, and a leaked *session* token
  expires in 14 days and can be revoked via `POST /api/auth/logout`
  (or by rotating the OTP secret).
- The ostore token ogit itself uses never leaves the server. Recommended:
  scope it `rw` on the `git/` prefix, so even a full ogit compromise cannot
  touch other ostore data (verified: outside-prefix reads get 403).

### How to push

```bash
# 1. Log in (FE “OTP login”, or API):
TOKEN=$(curl -s -X POST -H 'Content-Type: application/json' \
  -d '{"code":"123456"}' https://<host>/ogit/api/auth/login | jq -r .token)

# 2a. New repo, then push:
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"hello","visibility":"private","init_readme":true}' https://<host>/ogit/api/repos
git clone https://ogit:$TOKEN@<host>/ogit/hello.git   # or paste the
cd hello                                              # “with token” URL from the FE
git push origin main

# 2b. Existing local repo:
git remote add ogit https://ogit:$TOKEN@<host>/ogit/hello.git
git push ogit main

# 2c. No git at hand? Use the FE “Upload files” — files become one commit.
```

### Security notes (what is and isn’t guaranteed)

Guaranteed by construction:

- TLS in transit as deployed (ogit binds loopback; publish only via a TLS
  terminator/tunnel that forwards `<base>/` untouched).
- OTP codes are single-use per time step (monotonic replay guard, persisted
  across restarts) and login is rate-limited per client IP.
- Session tokens are 256-bit CSPRNG, stored server-side only as SHA-256
  hashes, expiring, revocable. The TOTP secret never leaves the server host.
- Every write stores into ostore **before** the push is acknowledged;
  ostore `PUT`s are atomic with client-supplied SHA-256 verification, and
  cluster replication (enable the `git` prefix in ostore) gives follower
  copies. A successful push response means the refs are in ostore.
- Import-from-URL is SSRF-guarded (http(s) only, no embedded credentials,
  private/loopback hosts blocked unless explicitly allowed); repo/branch/
  path/author inputs are validated against option/traversal injection
  before any `git` subprocess runs (argv arrays only, never a shell).

Not guaranteed / residual risk:

- Whoever holds a live session token can act until it expires or is revoked
  (e.g. a token pasted into a clone URL in shell history/ps output). Prefer
  the FE clone-box copy flow, log out on shared machines, rotate by
  re-login + logout.
- Browser XSS would expose a stored session token; mitigated with a strict
  CSP/security headers and zero third-party scripts, not eliminated.
- DNS-rebinding against import targets is out of scope (no resolve-and-pin);
  treat `OGIT_IMPORT_ALLOW_PRIVATE=1` as trusted-network only.
- Single ogit instance per ostore prefix (in-process per-repo locks);
  storage HA comes from ostore replication, process HA is a restart away
  (the materialization cache is rebuildable from ostore).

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
| GET | `/api/repos/{name}/search?q=&ref=&path=&regex=&case=` | Code search. Token queries use the persistent inverted index (BM25, `engine: pidx-bm25` (vendored pure-C pidx engine, see `vendor/pidx/`)); regex/case-sensitive queries use exact `git grep`. See `docs/intel-and-search-evaluation.md`. |
| GET | `/api/repos/{name}/symbols|outline|definition|references|deps|graph|related|stats` | Code intelligence over the per-commit index (see `docs/api-gitops-intel.md`) |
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
  local walk vs remote list → upload changed/new files in order groups
  objects/**, info/**  →  refs/**, packed-refs  →  HEAD, config
  (small objects via ostore /api/batch, large packs via streaming PUT,
   bounded parallelism of 4; sync_in downloads likewise)
  → DELETE remote-only files
```

Commit-point property: a concurrent reader syncing in sees either the old
refs (with some extra unreferenced objects — harmless) or the new refs with
all objects already present. ogit is a **single instance** per ostore prefix:
per-repo locks are in-process, so run exactly one ogit per prefix (the same
single-instance discipline ostore itself uses).

## Known limits (honest list)

- **Cloudflare Tunnel upload limit (empirical)**: a single git-push request
  over ~100 MB is rejected at the Cloudflare edge with **413** on free-tier
  zones (verified: 150 MB pack → 413 in ~9 s via tunnel; same pack via
  direct/localhost push succeeds). Downloads have no such cap (150 MB clone
  via tunnel verified, md5-identical). Workarounds for very large pushes:
  push refs incrementally (per-branch pushes split the pack), or push the
  initial large history over a direct path to ogit (LAN/Tailscale/SSH
  forward to the ogit port) and use the tunnel for everyday remotes.
  Clone/fetch responses stream (no spooling); sync between ogit and ostore
  uses parallel transfers + ostore batch writes for small objects.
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
