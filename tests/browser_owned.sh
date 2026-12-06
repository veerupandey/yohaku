set -eu
"$YOHAKU_BROWSER_TOOLCHAIN/bin/python" - <<'PY'
from pathlib import Path
from playwright.sync_api import sync_playwright

with sync_playwright() as playwright:
    browser = playwright.chromium.launch()
    page = browser.new_page()
    page.set_content("""<button onclick="document.querySelector('output').textContent = 'yohaku fixture'">Generate fixture</button><output></output>""")
    page.get_by_role("button", name="Generate fixture").click()
    Path("result").write_text(page.locator("output").inner_text() + "\n")
    browser.close()
PY
