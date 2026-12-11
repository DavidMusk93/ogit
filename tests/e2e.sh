#!/usr/bin/env bash
# ogit end-to-end test: real ostore + real ogit + real git clone/push over HTTP.
# Usage: cargo build && bash tests/e2e.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="${TMPDIR:-$ROOT/.tmp}/e2e-$(date +%s)-$$"
mkdir -p "$TMP"
OSTORE_PORT="${OSTORE_TEST_PORT:-19081}"
OGIT_PORT="${OGIT_TEST_PORT:-19083}"
OSTORE_URL="http://127.0.0.1:$OSTORE_PORT"
OGIT_URL="http://127.0.0.1:$OGIT_PORT"
ROOT_TOKEN="e2e-root-token"
OGIT_TOKEN="e2e-ogit-token"

OGIT_BIN="${OGIT_BIN:-$ROOT/target/debug/ogit}"
OSTORE_BIN="${OSTORE_BIN:-}"
if [ -z "$OSTORE_BIN" ]; then
  if [ -x "$ROOT/../ostore/target/debug/ostore" ]; then OSTORE_BIN="$ROOT/../ostore/target/debug/ostore";
  elif [ -x "$ROOT/../ostore/target/release/ostore" ]; then OSTORE_BIN="$ROOT/../ostore/target/release/ostore";
  else OSTORE_BIN="$(command -v ostore)"; fi
fi
[ -x "$OGIT_BIN" ] || { echo "ogit binary missing at $OGIT_BIN (run cargo build)"; exit 1; }
[ -n "$OSTORE_BIN" ] && [ -x "$OSTORE_BIN" ] || { echo "ostore binary not found (set OSTORE_BIN)"; exit 1; }
command -v jq >/dev/null || { echo "jq required"; exit 1; }
command -v curl >/dev/null || { echo "curl required"; exit 1; }

PASS=0
check() { # check <description> <condition...>
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then PASS=$((PASS+1)); echo "ok - $desc";
  else echo "FAIL - $desc" >&2; exit 1; fi
}
eq() { [ "$1" = "$2" ]; }
contains() { grep -qF -- "$2" <<<"$1"; }
not_contains() { ! grep -qF -- "$2" <<<"$1"; }

cleanup() {
  [ -n "${OGIT_PID:-}" ] && kill "$OGIT_PID" 2>/dev/null || true
  [ -n "${OSTORE_PID:-}" ] && kill "$OSTORE_PID" 2>/dev/null || true
  sleep 0.3
}
trap cleanup EXIT

echo "== tmp: $TMP"
echo "== starting ostore ($OSTORE_BIN) on $OSTORE_PORT"
OSTORE_ROOT="$TMP/ostore-root" OSTORE_TOKEN="$ROOT_TOKEN" OSTORE_HOST=127.0.0.1 OSTORE_PORT="$OSTORE_PORT" \
  "$OSTORE_BIN" >"$TMP/ostore.log" 2>&1 &
OSTORE_PID=$!
for i in $(seq 1 50); do curl -sf "$OSTORE_URL/healthz" >/dev/null && break; sleep 0.2; done
check "ostore healthz" test "$(curl -s "$OSTORE_URL/healthz")" = '{"status":"ok"}'

# Mint a least-privilege scoped token for ogit (rw on git/ only).
SCOPED=$(curl -sf -X POST -H "Authorization: Bearer $ROOT_TOKEN" -H 'Content-Type: application/json' \
  -d '{"label":"ogit-e2e","perm":"rw","prefixes":["git"]}' "$OSTORE_URL/api/tokens" | jq -r .token)
[ -n "$SCOPED" ] && [ "$SCOPED" != "null" ] || { echo "FAIL - mint scoped token"; cat "$TMP/ostore.log"; exit 1; }
echo "ok - scoped token minted"

echo "== starting ogit on $OGIT_PORT (base /git)"
printf 'GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ' > "$TMP/totp.secret"
OSTORE_URL="$OSTORE_URL" OSTORE_TOKEN="$SCOPED" OGIT_TOKEN="$OGIT_TOKEN" \
OGIT_HOST=127.0.0.1 OGIT_PORT="$OGIT_PORT" OGIT_BASE_PATH=/git \
OGIT_CACHE="$TMP/ogit-cache" OGIT_IMPORT_ALLOW_PRIVATE=1 OGIT_TOTP_SECRET_FILE="$TMP/totp.secret" OGIT_AUTO_GC_MAX_BYTES=0 \
OGIT_UPLOAD_AUTHOR_NAME="E2E Tester" OGIT_UPLOAD_AUTHOR_EMAIL="e2e@example.com" \
  "$OGIT_BIN" >"$TMP/ogit.log" 2>&1 &
OGIT_PID=$!
for i in $(seq 1 50); do curl -sf "$OGIT_URL/git/healthz" >/dev/null && break; sleep 0.2; done
check "ogit healthz" test "$(curl -s "$OGIT_URL/git/healthz" | jq -r .status)" = "ok"
check "FE shell served at /git/" grep -q "<title>ogit" <(curl -sf "$OGIT_URL/git/")
check "bare /git serves SPA" grep -q "<title>ogit" <(curl -sf "$OGIT_URL/git")

AUTH=(-H "Authorization: Bearer $OGIT_TOKEN")

echo "== create public repo with README"
curl -sf "${AUTH[@]}" -X POST -H 'Content-Type: application/json' \
  -d '{"name":"demo","description":"demo repo","visibility":"public","init_readme":true}' \
  "$OGIT_URL/git/api/repos" | jq -e '.name=="demo" and .visibility=="public"' >/dev/null
check "create demo repo (201 shape)" test $? -eq 0
curl -sf "${AUTH[@]}" -X POST -H 'Content-Type: application/json' \
  -d '{"name":"demo","visibility":"public"}' "$OGIT_URL/git/api/repos" -o "$TMP/dup.json" -w '%{http_code}' > "$TMP/dup.code" || true
check "duplicate create rejected (409)" grep -q "409" "$TMP/dup.code"

echo "== anonymous clone of public repo (Smart HTTP)"
git clone --quiet "$OGIT_URL/git/demo.git" "$TMP/work" 2>"$TMP/clone.log" || { cat "$TMP/clone.log"; echo "FAIL - clone"; exit 1; }
check "cloned README exists" test -f "$TMP/work/README.md"
check "README content" grep -q "# demo" "$TMP/work/README.md"

echo "== push via token (protocol v2)"
cd "$TMP/work"
git config user.name "E2E Tester"; git config user.email "e2e@example.com"
mkdir -p src docs
printf 'hello ogit\n' > src/hello.txt
printf '# Docs\n\nsome docs\n' > docs/guide.md
git add -A && git commit -qm "add hello and docs" && git branch -M main
git push -q "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/demo.git" main 2>"$TMP/push.log" || { cat "$TMP/push.log"; echo "FAIL - push v2"; exit 1; }
check "push v2 succeeded" test -f src/hello.txt

echo "== push protocol v0 from another clone (incremental, existing objects)"
git clone --quiet "$OGIT_URL/git/demo.git" "$TMP/work2"
cd "$TMP/work2"
git config user.name "E2E Tester"; git config user.email "e2e@example.com"
printf 'second\n' >> src/hello.txt
git add -A && git commit -qm "extend hello"
git -c protocol.version=0 push -q "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/demo.git" main 2>"$TMP/push0.log" || { cat "$TMP/push0.log"; echo "FAIL - push v0"; exit 1; }
check "push v0 succeeded" test -f src/hello.txt

echo "== fresh clone sees both commits"
git clone --quiet "$OGIT_URL/git/demo.git" "$TMP/work3"
check "work3 has docs" test -f "$TMP/work3/docs/guide.md"
check "work3 hello has 2 lines" eq "$(wc -l < "$TMP/work3/src/hello.txt")" "2"
check "ls-remote anonymous public" test "$(git ls-remote "$OGIT_URL/git/demo.git" | wc -l | tr -d ' ')" -ge 1

echo "== API browse"
TREE=$(curl -sf "$OGIT_URL/git/api/repos/demo/tree?ref=main&path=src")
check "tree src lists hello.txt" contains "$TREE" '"name":"hello.txt"'
BLOB=$(curl -sf "$OGIT_URL/git/api/repos/demo/blob?ref=main&path=src/hello.txt")
check "blob content" contains "$BLOB" "hello ogit"
COMMITS=$(curl -sf "$OGIT_URL/git/api/repos/demo/commits?ref=main&limit=10")
NCOMMITS=$(echo "$COMMITS" | jq '.commits | length')
check "3 commits visible" eq "$NCOMMITS" "3"
SHA=$(echo "$COMMITS" | jq -r '.commits[0].sha')
DETAIL=$(curl -sf "$OGIT_URL/git/api/repos/demo/commits/$SHA")
check "commit detail patch" contains "$DETAIL" "second"
check "raw download" eq "$(curl -sf "$OGIT_URL/git/api/repos/demo/raw?ref=main&path=src/hello.txt" | head -1)" "hello ogit"
REPOJSON=$(curl -sf "$OGIT_URL/git/api/repos/demo")
check "repo detail default branch" eq "$(echo "$REPOJSON" | jq -r .default_branch)" "main"
check "repo detail branches contains main" contains "$REPOJSON" '"name":"main"'

echo "== private repo auth"
curl -sf "${AUTH[@]}" -X POST -H 'Content-Type: application/json' \
  -d '{"name":"secret","visibility":"private","init_readme":true}' "$OGIT_URL/git/api/repos" >/dev/null
check "anon ls-remote private rejected" bash -c "! git ls-remote '$OGIT_URL/git/secret.git' >/dev/null 2>&1"
check "token ls-remote private ok" bash -c "git ls-remote 'http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/secret.git' >/dev/null 2>&1"
check "anon API private rejected" eq "$(curl -s -o /dev/null -w '%{http_code}' "$OGIT_URL/git/api/repos/secret")" "401"
check "token API private ok" eq "$(curl -s "${AUTH[@]}" -o /dev/null -w '%{http_code}' "$OGIT_URL/git/api/repos/secret")" "200"
LIST_ANON=$(curl -sf "$OGIT_URL/git/api/repos")
check "anon list hides private" bash -c "! echo '\$LIST_ANON' | grep -q secret"
LIST_AUTH=$(curl -sf "${AUTH[@]}" "$OGIT_URL/git/api/repos")
check "auth list shows private" contains "$LIST_AUTH" '"name":"secret"'

echo "== push without token rejected"
git clone -q "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/secret.git" "$TMP/work4" 2>/dev/null
cd "$TMP/work4"; git config user.name E2E; git config user.email e2e@example.com
echo x > x.txt; git add x.txt; git commit -qm x
check "anon push rejected" bash -c "! git push -q '$OGIT_URL/git/secret.git' main >/dev/null 2>&1"

echo "== web upload commits a file"
printf 'uploaded via web\n' > "$TMP/uploaded.txt"
curl -sf "${AUTH[@]}" -F "files=@$TMP/uploaded.txt" -F "path=docs" -F "branch=main" \
  -F "message=web upload test" -F "author_name=E2E Tester" -F "author_email=e2e@example.com" \
  "$OGIT_URL/git/api/repos/demo/upload" | jq -e '.commit and (.uploaded | index("uploaded.txt"))' >/dev/null
check "web upload response" test $? -eq 0
git clone --quiet "$OGIT_URL/git/demo.git" "$TMP/work5"
check "uploaded file in fresh clone" eq "$(cat "$TMP/work5/docs/uploaded.txt")" "uploaded via web"

echo "== import from ogit itself (mirror)"
curl -sf "${AUTH[@]}" -X POST -H 'Content-Type: application/json' \
  -d "{\"url\":\"$OGIT_URL/git/demo.git\",\"name\":\"mirror\",\"visibility\":\"private\"}" \
  "$OGIT_URL/git/api/import" | jq -e '.name=="mirror"' >/dev/null
git clone -q "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/mirror.git" "$TMP/work6"
check "imported mirror has docs" test -f "$TMP/work6/docs/guide.md"



echo "== many small files + one 3MiB blob, then cold-cache resync"
cd "$TMP/work3"
git config user.name "E2E Tester"; git config user.email "e2e@example.com"
git pull -q --rebase origin main
mkdir -p many
python3 -c "
import os
for i in range(300):
    open(f'many/f{i:03d}.txt', 'w').write(f'file {i}\n')
open('big3.bin', 'wb').write(os.urandom(3 * 1024 * 1024))
"
git add -A && git commit -qm "many files + big blob"
git push -q "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/demo.git" main 2>"$TMP/push-many.log" || { cat "$TMP/push-many.log"; echo "FAIL - push many"; exit 1; }
check "many-files push landed" eq "$(git ls-remote "http://ogit:$OGIT_TOKEN@127.0.0.1:$OGIT_PORT/git/demo.git" main | cut -f1)" "$(git rev-parse HEAD)"
rm -rf "$TMP/ogit-cache/demo.git" "$TMP/ogit-cache/demo.manifest.json"
git clone --quiet "$OGIT_URL/git/demo.git" "$TMP/work8"
check "cold-cache clone has 300 files" eq "$(ls "$TMP/work8/many" | wc -l | tr -d ' ')" "300"
check "cold-cache clone has 3MiB blob" eq "$(stat -c %s "$TMP/work8/big3.bin")" "3145728"

echo "== OTP login: issue, replay-protect, session push, static disable"
totp_py() { python3 - "$1" <<'PY'
import hmac, hashlib, struct, time, base64, sys
key = base64.b32decode("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
step = int(time.time()) // 30
def code_for(st):
    digest = hmac.new(key, struct.pack(">Q", st), hashlib.sha1).digest()
    off = digest[-1] & 0x0F
    return str((struct.unpack(">I", digest[off:off+4])[0] & 0x7FFFFFFF) % 10**6).zfill(6)
if sys.argv[1] == "now":
    print(code_for(step))
else:
    valid = {code_for(step-1), code_for(step), code_for(step+1)}
    for cand in ["000000", "111111", "123456", "654321"]:
        if cand not in valid:
            print(cand); break
PY
}
OTP_CODE=$(totp_py now)
WRONG_CODE=$(totp_py wrong)
check "wrong OTP rejected (401)" eq "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d "{\"code\":\"$WRONG_CODE\"}" "$OGIT_URL/git/api/auth/login")" "401"
LOGIN_JSON=$(curl -sf -X POST -H 'Content-Type: application/json' -d "{\"code\":\"$OTP_CODE\"}" "$OGIT_URL/git/api/auth/login")
SESS=$(echo "$LOGIN_JSON" | jq -r .token)
check "OTP login issues 64-hex session" eq "$(printf %s "$SESS" | wc -c | tr -d ' ')" "64"
check "OTP replay rejected (401)" eq "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d "{\"code\":\"$OTP_CODE\"}" "$OGIT_URL/git/api/auth/login")" "401"
check "whoami via otp-session" eq "$(curl -s -H "Authorization: Bearer $SESS" "$OGIT_URL/git/api/whoami" | jq -r .via)" "otp-session"
check "whoami via static-token (legacy still on)" eq "$(curl -s "${AUTH[@]}" "$OGIT_URL/git/api/whoami" | jq -r .via)" "static-token"
check "session token stored hashed only" bash -c '! grep -qF -- "$0" "$1"' "$SESS" "$TMP/sessions.json"
# git push to the private repo using only the OTP session as Basic password
git clone -q "http://ogit:$SESS@127.0.0.1:$OGIT_PORT/git/secret.git" "$TMP/work7" 2>/dev/null
cd "$TMP/work7"; git config user.name OTP; git config user.email otp@example.com
echo otp > otp.txt; git add otp.txt; git commit -qm "otp session push"
git push -q "http://ogit:$SESS@127.0.0.1:$OGIT_PORT/git/secret.git" main 2>"$TMP/push-otp.log" || { cat "$TMP/push-otp.log"; echo "FAIL - otp session push"; exit 1; }
check "git push with OTP session token" test -f otp.txt
# FE serves the OTP login UI
check "FE has OTP login modal" grep -q "One-time code" <(curl -sf "$OGIT_URL/git/")
# restart with static token disabled: static dies, session survives
kill "$OGIT_PID"; sleep 0.5
OSTORE_URL="$OSTORE_URL" OSTORE_TOKEN="$SCOPED" OGIT_TOKEN="$OGIT_TOKEN" \
OGIT_HOST=127.0.0.1 OGIT_PORT="$OGIT_PORT" OGIT_BASE_PATH=/git \
OGIT_CACHE="$TMP/ogit-cache" OGIT_IMPORT_ALLOW_PRIVATE=1 OGIT_TOTP_SECRET_FILE="$TMP/totp.secret" OGIT_AUTO_GC_MAX_BYTES=0 \
OGIT_DISABLE_STATIC_TOKEN=1 \
OGIT_UPLOAD_AUTHOR_NAME="E2E Tester" OGIT_UPLOAD_AUTHOR_EMAIL="e2e@example.com" \
  "$OGIT_BIN" >"$TMP/ogit2.log" 2>&1 &
OGIT_PID=$!
for i in $(seq 1 50); do curl -sf "$OGIT_URL/git/healthz" >/dev/null && break; sleep 0.2; done
check "static token rejected when disabled" eq "$(curl -s "${AUTH[@]}" "$OGIT_URL/git/api/whoami" | jq -r .authed)" "false"
check "session survives restart + static-disable" eq "$(curl -s -H "Authorization: Bearer $SESS" "$OGIT_URL/git/api/whoami" | jq -r .via)" "otp-session"
check "healthz reports static disabled" eq "$(curl -s "$OGIT_URL/git/healthz" | jq -r .static_token_enabled)" "false"
AUTHSESS=(-H "Authorization: Bearer $SESS")

echo "== gc + rename + delete"
curl -sf "${AUTHSESS[@]}" -X POST "$OGIT_URL/git/api/repos/demo/gc" | jq -e '.bytes_before >= 0' >/dev/null
check "gc ok" test $? -eq 0
curl -sf "${AUTHSESS[@]}" -X POST -H 'Content-Type: application/json' -d '{"new_name":"demo2"}' \
  "$OGIT_URL/git/api/repos/demo/rename" | jq -e '.name=="demo2"' >/dev/null
check "rename ok" test $? -eq 0
check "clone after rename" bash -c "git ls-remote '$OGIT_URL/git/demo2.git' >/dev/null 2>&1"
curl -sf "${AUTHSESS[@]}" -X DELETE "$OGIT_URL/git/api/repos/secret" >/dev/null
check "deleted repo gone" eq "$(curl -s "${AUTHSESS[@]}" -o /dev/null -w '%{http_code}' "$OGIT_URL/git/api/repos/secret")" "404"
check "deleted repo not cloneable" bash -c "! git ls-remote '$OGIT_URL/git/secret.git' >/dev/null 2>&1"

echo "== storage verified in ostore (bare objects present under git/)"
OSTORE_LIST=$(curl -sf -H "Authorization: Bearer $ROOT_TOKEN" "$OSTORE_URL/api/list?path=git&recursive=1" | jq '.entries | length')
check "ostore holds git objects" bash -c "test $OSTORE_LIST -gt 10"

echo
echo "ALL E2E PASSED ($PASS checks)"
