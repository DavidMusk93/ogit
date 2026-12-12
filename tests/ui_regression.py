#!/usr/bin/env python3
"""
ogit UI regression test (Playwright + headless Chromium).
Starts a real ostore + real ogit instance, seeds a multi-file Rust/Markdown
repository, and verifies all UI views, code-intelligence jumps, Git operations,
6-slot OTP login, command palette, and mobile responsiveness with zero console
or page errors.
"""

import base64
import hashlib
import hmac
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parent.parent
OGIT_BIN = os.environ.get("OGIT_BIN", str(ROOT / "target/debug/ogit"))
OSTORE_BIN = os.environ.get("OSTORE_BIN") or (
    str(ROOT.parent / "ostore/target/debug/ostore")
    if (ROOT.parent / "ostore/target/debug/ostore").exists()
    else str(ROOT.parent / "ostore/target/release/ostore")
)
OSTORE_PORT = int(os.environ.get("OSTORE_UI_PORT", "19181"))
OGIT_PORT = int(os.environ.get("OGIT_UI_PORT", "19183"))
OSTORE_URL = f"http://127.0.0.1:{OSTORE_PORT}"
OGIT_URL = f"http://127.0.0.1:{OGIT_PORT}"
ROOT_TOKEN = "ui-root-token"
OGIT_TOKEN = "ui-ogit-token"
TOTP_SECRET = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"


def totp_now() -> str:
    key = base64.b32decode(TOTP_SECRET)
    step = int(time.time()) // 30
    digest = hmac.new(key, struct.pack(">Q", step), hashlib.sha1).digest()
    off = digest[-1] & 0x0F
    code = (struct.unpack(">I", digest[off : off + 4])[0] & 0x7FFFFFFF) % 10**6
    return str(code).zfill(6)


def http_json(url, method="GET", body=None, token=None):
    headers = {}
    data = None
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode())


def wait_ok(url):
    for _ in range(60):
        try:
            with urllib.request.urlopen(url, timeout=2) as r:
                if r.status == 200:
                    return
        except Exception:
            time.sleep(0.2)
    raise RuntimeError(f"Service did not become ready: {url}")


def main():
    tmp = Path(tempfile.mkdtemp(prefix="ogit-ui-reg-"))
    shots = ROOT / ".tmp" / "ui-shots"
    shots.mkdir(parents=True, exist_ok=True)
    procs = []
    passed = 0

    def check(name, cond):
        nonlocal passed
        if not cond:
            raise AssertionError(f"FAIL: {name}")
        passed += 1
        print(f"ok - {name}")

    try:
        ostore_env = os.environ.copy()
        ostore_env.update({
            "OSTORE_ROOT": str(tmp / "ostore-root"),
            "OSTORE_TOKEN": ROOT_TOKEN,
            "OSTORE_HOST": "127.0.0.1",
            "OSTORE_PORT": str(OSTORE_PORT),
        })
        p_os = subprocess.Popen(
            [OSTORE_BIN], env=ostore_env,
            stdout=open(tmp / "ostore.log", "wb"),
            stderr=subprocess.STDOUT,
        )
        procs.append(p_os)
        wait_ok(f"{OSTORE_URL}/healthz")

        scoped = http_json(
            f"{OSTORE_URL}/api/tokens",
            method="POST",
            body={"label": "ogit-ui", "perm": "rw", "prefixes": ["git"]},
            token=ROOT_TOKEN,
        )["token"]

        (tmp / "totp.secret").write_text(TOTP_SECRET)
        ogit_env = os.environ.copy()
        ogit_env.update({
            "OSTORE_URL": OSTORE_URL,
            "OSTORE_TOKEN": scoped,
            "OGIT_TOKEN": OGIT_TOKEN,
            "OGIT_HOST": "127.0.0.1",
            "OGIT_PORT": str(OGIT_PORT),
            "OGIT_BASE_PATH": "/ogit",
            "OGIT_CACHE": str(tmp / "ogit-cache"),
            "OGIT_TOTP_SECRET_FILE": str(tmp / "totp.secret"),
            "OGIT_AUTO_GC_MAX_BYTES": "0",
            "OGIT_UPLOAD_AUTHOR_NAME": "UI Tester",
            "OGIT_UPLOAD_AUTHOR_EMAIL": "ui@example.com",
        })
        p_og = subprocess.Popen(
            [OGIT_BIN], env=ogit_env,
            stdout=open(tmp / "ogit.log", "wb"),
            stderr=subprocess.STDOUT,
        )
        procs.append(p_og)
        wait_ok(f"{OGIT_URL}/ogit/healthz")

        # Seed a rich repository via API
        http_json(
            f"{OGIT_URL}/ogit/api/repos",
            method="POST",
            body={
                "name": "atlas",
                "description": "代码分析与可视化测试仓库",
                "visibility": "public",
                "init_readme": False,
            },
            token=OGIT_TOKEN,
        )
        http_json(
            f"{OGIT_URL}/ogit/api/repos/atlas/contents",
            method="PUT",
            body={
                "branch": "main",
                "path": "README.md",
                "content": "# Atlas\n\n查看核心引擎 [src/lib.rs](src/lib.rs#L8) 和辅助函数 [src/helper.rs](src/helper.rs)。\n\n```rust\nlet e = Engine { value: 7 };\n```\n",
                "message": "init README with relative links",
            },
            token=OGIT_TOKEN,
        )
        http_json(
            f"{OGIT_URL}/ogit/api/repos/atlas/contents",
            method="PUT",
            body={
                "branch": "main",
                "path": "src/helper.rs",
                "content": "pub fn compute_magic(x: i32) -> i32 {\n    x * 42\n}\n",
                "message": "add helper",
            },
            token=OGIT_TOKEN,
        )
        http_json(
            f"{OGIT_URL}/ogit/api/repos/atlas/contents",
            method="PUT",
            body={
                "branch": "main",
                "path": "src/lib.rs",
                "content": "mod helper;\nuse crate::helper::compute_magic;\n\npub struct Engine {\n    pub value: i32,\n}\n\nimpl Engine {\n    pub fn run(&self) -> i32 {\n        compute_magic(self.value)\n    }\n}\n",
                "message": "add engine calling compute_magic",
            },
            token=OGIT_TOKEN,
        )

        console_errors = []
        page_errors = []
        bad_responses = []

        with sync_playwright() as pw:
            launch_kw = {"headless": True}
            for cand in sorted(Path("/root/.cache/ms-playwright").glob("chromium-*/chrome-linux*/chrome"), reverse=True):
                if cand.exists():
                    launch_kw["executable_path"] = str(cand)
                    break
            browser = pw.chromium.launch(**launch_kw)
            ctx = browser.new_context(viewport={"width": 1440, "height": 900})
            page = ctx.new_page()
            page.on("console", lambda m: console_errors.append(m.text) if m.type == "error" else None)
            page.on("pageerror", lambda e: page_errors.append(str(e)))
            page.on("response", lambda r: bad_responses.append(f"{r.status} {r.url}") if r.status >= 500 else None)

            # 1. Repo List
            page.goto(f"{OGIT_URL}/ogit/", wait_until="networkidle")
            page.wait_for_selector(".repo-row")
            check("repo list renders atlas", "atlas" in page.inner_text("#app"))
            page.screenshot(path=str(shots / "01-list.png"))

            # 2. Click into repo -> Tree + full-width README + relative link jump
            page.click(".repo-name")
            page.wait_for_selector(".readme")
            check("README renders full-width card", "Atlas" in page.inner_text(".readme"))
            page.screenshot(path=str(shots / "02-repo-tree.png"))

            # Click relative markdown link [src/lib.rs](src/lib.rs#L8)
            page.click('.readme a[href*="src/lib.rs"]')
            page.wait_for_selector(".codeview")
            check("markdown relative link jumps to src/lib.rs#L8", "src/lib.rs" in page.url and "#L8" in page.url)
            check("line L8 highlighted", page.locator("#L8.hl").count() == 1)

            # 3. Living Code Blob: Outline, Deps, Blame, Symbol Popover Jump!
            page.wait_for_selector("#intel-body .intel-item")
            check("outline inspector shows Engine and run", "Engine" in page.inner_text("#intel-body") and "run" in page.inner_text("#intel-body"))
            page.screenshot(path=str(shots / "03-blob-intel.png"))

            # Switch inspector to Deps tab and verify clickable import
            page.click('.intel-tab[data-it="deps"]')
            page.wait_for_selector('#intel-body a[href*="src/helper.rs"]')
            check("deps inspector resolves src/helper.rs", "src/helper.rs" in page.inner_text("#intel-body"))

            # Toggle Blame
            page.click("#btn-blame")
            page.wait_for_selector(".blame-cell")
            check("inline blame gutter renders", page.locator(".blame-cell").count() > 0)

            # Click identifier `compute_magic` -> Symbol Popover -> Jump to definition!
            page.locator('.sym-tok[data-sym="compute_magic"]').last.click()
            page.wait_for_selector(".sym-pop .sym-pop-row")
            check("symbol popover shows definition in src/helper.rs", "src/helper.rs" in page.inner_text(".sym-pop"))
            page.screenshot(path=str(shots / "04-symbol-popover.png"))

            page.locator('.sym-pop a[href*="src/helper.rs"]').first.click()
            page.wait_for_url("**/src/helper.rs**")
            page.wait_for_selector(".codeview")
            check("symbol click jumps to src/helper.rs#L1", "src/helper.rs" in page.url and "#L1" in page.url)

            # 4. Command Palette (Cmd+K / button)
            page.click("#cmd-btn")
            page.wait_for_selector("#cmd-inp")
            page.fill("#cmd-inp", "@Engine")
            page.wait_for_selector(".cmd-item")
            time.sleep(0.3)
            check("command palette @Engine finds symbol", "Engine" in page.inner_text("#cmd-list"))
            page.keyboard.press("Escape")

            # 5. OTP 6-slot login
            page.click("#auth-btn")
            page.wait_for_selector(".otp-slot")
            check("6-slot OTP modal opens", page.locator(".otp-slot").count() == 6)
            page.screenshot(path=str(shots / "05-otp-modal.png"))
            page.fill("#otp-inp", totp_now())
            page.wait_for_selector("#auth-btn.authed")
            check("6-slot OTP auto-submits and logs in", "Signed in" in page.inner_text("#auth-btn"))

            # 6. Branches & Tags UI -> create branch via UI
            page.click('.tab[href*="/branches"]')
            page.wait_for_selector("#btn-new-br")
            page.click("#btn-new-br")
            page.fill("#nb-name", "feat/ui-test")
            page.click("#nb-ok")
            page.wait_for_selector('a:has-text("feat/ui-test")')
            check("UI creates branch feat/ui-test", "feat/ui-test" in page.inner_text("#repo-body"))
            page.screenshot(path=str(shots / "06-branches.png"))

            # 7. Inline edit on feat/ui-test -> Compare & Merge via UI!
            page.goto(f"{OGIT_URL}/ogit/atlas/blob/feat%2Fui-test/src/helper.rs", wait_until="networkidle")
            page.wait_for_selector("#btn-edit-file")
            page.click("#btn-edit-file")
            page.wait_for_selector("#ed-content")
            page.fill("#ed-content", "pub fn compute_magic(x: i32) -> i32 {\n    x * 42 + 1\n}\n")
            page.fill("#ed-msg", "bump magic by 1")
            page.click("#ed-save")
            page.wait_for_function('() => (document.querySelector(".codeview")?.innerText || "").includes("x * 42 + 1")', timeout=10000)
            check("inline file edit commits and displays updated code", "x * 42 + 1" in page.inner_text(".codeview"))

            page.goto(f"{OGIT_URL}/ogit/atlas/compare/main...feat%2Fui-test", wait_until="networkidle")
            page.wait_for_selector("#mg-run")
            check("compare page shows mergeable banner", "Mergeable" in page.inner_text("#cmp-out"))
            page.screenshot(path=str(shots / "07-compare-merge.png"))
            page.click("#mg-run")
            page.wait_for_url("**/commits/**")
            check("UI merge succeeds and navigates to commits", "bump magic by 1" in page.inner_text("#repo-body"))

            # 8. Search page (code & symbol)
            page.click('.tab[href*="/search"]')
            page.wait_for_selector("#s-q")
            page.fill("#s-q", "compute_magic")
            page.click("#s-go")
            page.wait_for_selector('#s-out a[href*="src/lib.rs"]')
            check("code search finds compute_magic", "src/lib.rs" in page.inner_text("#s-out"))

            # 9. Graph & Insights page
            page.click('.tab[href*="/graph"]')
            page.wait_for_selector("#g-svg .g-node")
            page.wait_for_selector(".heatmap")
            check("dependency graph renders SVG nodes and edges", page.locator("#g-svg .g-node").count() >= 2 and page.locator("#g-svg .g-edge").count() >= 1)
            check("insights renders heatmap and language breakdown", "Rust" in page.inner_text("#insights-root"))
            page.screenshot(path=str(shots / "08-graph-insights.png"))

            # 10. Mobile viewport checks (390x844 & 360x800) — zero horizontal overflow!
            def assert_no_overflow(label):
                m = page.evaluate("""() => {
                    const sw = document.documentElement.scrollWidth;
                    const iw = window.innerWidth;
                    const auth = document.querySelector('#auth-btn')?.getBoundingClientRect();
                    const cmd = document.querySelector('#cmd-btn')?.getBoundingClientRect();
                    return { sw, iw, authRight: auth ? auth.right : 0, cmdRight: cmd ? cmd.right : 0 };
                }""")
                check(f"mobile {label}: no horizontal overflow (sw={m['sw']}<=iw={m['iw']})", m["sw"] <= m["iw"] + 1)
                check(f"mobile {label}: topbar buttons inside viewport", m["authRight"] <= m["iw"] + 1 and m["cmdRight"] <= m["iw"] + 1)

            page.set_viewport_size({"width": 390, "height": 844})
            page.goto(f"{OGIT_URL}/ogit/", wait_until="networkidle")
            page.wait_for_selector(".repo-row")
            assert_no_overflow("list")
            check("mobile UI language is English", page.evaluate("() => document.documentElement.lang") == "en")
            touch_h = page.evaluate("() => { const b = document.querySelector('#auth-btn'); return b ? b.getBoundingClientRect().height : 0; }")
            # Desktop-emulated viewport reports pointer:fine, so the coarse-pointer
            # 40px rule does not apply here; the base 32px control height is the floor.
            check(f"mobile control height floor (auth-btn h={touch_h})", touch_h >= 32)
            page.screenshot(path=str(shots / "09-mobile-list.png"))

            page.goto(f"{OGIT_URL}/ogit/atlas", wait_until="networkidle")
            page.wait_for_selector(".readme")
            assert_no_overflow("repo-tree")
            page.screenshot(path=str(shots / "09-mobile.png"))

            page.goto(f"{OGIT_URL}/ogit/atlas/blob/main/src/lib.rs", wait_until="networkidle")
            page.wait_for_selector(".codeview")
            assert_no_overflow("blob")
            page.locator('.sym-tok[data-sym="compute_magic"]').last.click()
            page.wait_for_selector(".sym-pop .sym-pop-row")
            pop_box = page.locator(".sym-pop").bounding_box()
            check("mobile symbol popover fits inside viewport", pop_box is not None and pop_box["x"] >= 0 and (pop_box["x"] + pop_box["width"]) <= 391)
            page.screenshot(path=str(shots / "10-mobile-blob-pop.png"))
            page.keyboard.press("Escape")

            page.goto(f"{OGIT_URL}/ogit/atlas/branches", wait_until="networkidle")
            page.wait_for_selector(".commit-row")
            assert_no_overflow("branches")

            page.set_viewport_size({"width": 360, "height": 800})
            page.goto(f"{OGIT_URL}/ogit/atlas", wait_until="networkidle")
            page.wait_for_selector(".readme")
            assert_no_overflow("360px-tree")

            browser.close()

        if console_errors:
            print("CONSOLE ERRORS:", console_errors, file=sys.stderr)
        if page_errors:
            print("PAGE ERRORS:", page_errors, file=sys.stderr)
        if bad_responses:
            print("BAD RESPONSES:", bad_responses, file=sys.stderr)
        check("zero console errors", len(console_errors) == 0)
        check("zero uncaught page errors", len(page_errors) == 0)
        check("zero 5xx API responses", len(bad_responses) == 0)
        print(f"\nALL UI REGRESSION TESTS PASSED ({passed} checks)")
        print(f"Screenshots saved under {shots}")
    finally:
        for p in procs:
            try:
                p.terminate()
                p.wait(timeout=3)
            except Exception:
                try:
                    p.kill()
                except Exception:
                    pass
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
