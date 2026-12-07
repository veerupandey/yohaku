# Yohaku on iPhone

Recorded directly on an iPhone 16 Pro Max via iPhone Mirroring (waits trimmed). One natural message in Telegram — no workflow scripts, no custom plugins, and no rigid orchestration.

<p align="center">
  <a href="https://github.com/veerupandey/yohaku/releases/download/v0.4.0/yohaku-iphone-demo.mp4">
    <img src="yohaku-iphone-demo.gif" width="300" alt="Real iPhone 16 Pro Max Telegram capture of Yohaku auditing bareandfair.ca, creating two studio visuals, and delivering a 4-page Q2 Launch Brief PDF">
  </a>
</p>

<p align="center">
  <a href="https://github.com/veerupandey/yohaku/releases/download/v0.4.0/yohaku-iphone-demo.mp4">Watch HD MP4 (2.2 MB)</a> · <a href="yohaku-iphone-demo-poster.png">Poster PNG</a>
</p>

---

## The Request

> *Can you audit bareandfair.ca on mobile and desktop, create 2 editorial studio photos using our real Saffron Face Oil bottle, and put together a 4-page Q2 Launch Brief PDF? Send the photos and PDF here.*

## What Yohaku Delivered (2m 37s)

1. **Live Desktop & Mobile Storefront Audit**
   - Opened [bareandfair.ca](https://bareandfair.ca) and the Saffron & Turmeric Face Oil page in a real browser at both desktop and mobile viewports, capturing live screenshots and product pricing (`$56 CAD` 30 mL / `$15` sample, `5.0 / 5` reviews, `$75+` free Canada shipping, BAF BFF rewards).
   - Caught four concrete conversion & content issues directly from the live pages:
     - The skin-quiz popup and cookie banner overlap the primary Buy button on first visit.
     - On mobile, the tall hero pushes price and Add to Cart below the fold.
     - Selecting the `$15` sample hides its bottle size.
     - The five-step ritual graphic contradicts the written directions, and *sea buckthorn* appears in key-ingredient chips while missing from the full INCI list.

2. **Two Studio Campaign Concepts — With Self-Checked Label Integrity**
   - Downloaded the official product bottle photo from `bareandfair.ca` and generated two vertical editorial concepts (*Golden Hour Botanical Ritual* and *Boutique Apothecary Shelf*) in parallel using a blind API secret.
   - Wrote and ran its own macOS Vision OCR check against the generated bottle labels, noticed slight micro-text drift on the small print, and automatically added a retouching callout on Page 3 instead of silently shipping altered label copy.

3. **Print-Ready 4-Page Executive PDF (`Bare-and-Fair-Launch-Brief.pdf`)**
   - Designed an editorial 4-page brief matching Bare & Fair’s palette (`#1C241E` forest, `#C89B3C` saffron, `#F6F1E9` warm linen, `EB Garamond` + `Work Sans`) and verified zero page clipping across all four pages:
     - **Page 1:** Cover & live storefront scorecard
     - **Page 2:** Real desktop & mobile browser screenshots + prioritized conversion fixes
     - **Page 3:** Side-by-side studio visuals, label-retouch flag, social copy & wholesale pitch
     - **Page 4:** Prioritized 14-day launch & conversion roadmap
