set -eu
"$YOHAKU_BROWSER_TOOLCHAIN/bin/python" - <<'PY'
from pathlib import Path
from playwright.sync_api import sync_playwright

with sync_playwright() as playwright:
    browser = playwright.chromium.launch()
    page = browser.new_page()
    reply = page.goto("https://example.com/", timeout=12000, wait_until="load")
    assert reply and reply.ok, f"Fixture site returned {reply.status if reply else 'no response'}"
    assert reply.url == "https://example.com/" and reply.body()
    Path("result").write_text("yohaku fixture\n")
    browser.close()
PY
