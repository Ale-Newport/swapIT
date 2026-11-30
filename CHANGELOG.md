# Changelog

All notable changes to Toolbox are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- **Keep awake** in the radial menu (*More › Keep awake*): keep the Mac on for 30 minutes, 1, 2,
  4 or 8 hours, or until you stop it. It uses `caffeinate`, lets the screen turn off, and with
  the Mac plugged in it keeps running with the lid closed. It ends when Toolbox quits.
- **iLovePDF / iLoveIMG actions in the radial menu**, all done on the Mac:
  - *Word:* merge several Word (or ODT, RTF, DOC…) documents into one `.docx`, each starting on
    a new page with the first one's styles; combine documents and PDFs into one PDF.
  - *PDF:* make scans searchable (OCR, the original pages untouched), split into single pages,
    rotate, add page numbers, PDF → PowerPoint, PDF/A for archiving, repair a damaged file,
    remove restrictions; watermark and organise pages open their tools.
  - *Images:* remove the background (macOS Vision, a transparent PNG), upscale 2×, crop and
    watermark.

- **Merge (and split) everything else** from the radial menu:
  - *PowerPoint and Keynote:* several decks into one `.pptx`, every slide with its own design,
    speaker notes, pictures, video and charts (a template two decks share is stored once);
    one deck into a file per slide.
  - *Excel, Numbers, ODS, CSV:* every sheet into one workbook, with formatting, formulas (still
    pointing at the right sheet), validations and filters; or the rows of several tables stacked
    into one, columns lined up by name (CSV stays CSV); one workbook into a file per sheet.
  - *Audio and video:* joined into one track or one video, without re-encoding when the files
    match, otherwise at one size, frame rate and format.
  - *Images:* one tall image, one wide image or a grid, next to *one PDF*.
  - *Text, Markdown, code, JSON, YAML:* joined into one file (JSON arrays into one array).

### Fixed

- **The shortcut no longer stops opening the ring** after the Mac has been idle, asleep or
  under memory pressure. macOS suspended (and could end) the hidden ring's web process; it now
  stays awake, is reloaded if it ever dies, every open is acknowledged and retried on a fresh
  page if it is not, and the shortcuts are re-registered when the Mac wakes. Details go to
  `~/Library/Logs/Toolbox/radial.log`.
- **The ring opens over full-screen apps again**, and the shortcut no longer leaves an invisible
  ring holding the keyboard there: the ring now lives in a panel of its own.
- **Open at login keeps Toolbox running:** the login item now restarts Toolbox if it ever
  crashes or is killed (not after Quit), and runs it as an interactive app.

## [0.2.0] — 2026-11-20

### Added

- **Homebrew:** `brew install --cask ale-newport/tap/toolbox` installs the universal
  app from the new [tap](https://github.com/Ale-Newport/homebrew-tap) and clears the
  quarantine flag so it opens normally (#4).
- **Web demo:** tools that need the Mac carry a "Mac app" tag on their cards and in the
  ⌘K palette, and open with a note and a download link instead of failing on the first
  file. Saving from a browser tool now downloads the file (#2).
- **DMG smoke test** workflow: after every release, the DMG is checksummed, installed,
  checked (universal binary, signature, version) and launched on an Apple Silicon and an
  Intel runner, and the Homebrew cask is installed the same way (#7).

### Changed

- About Toolbox and Finder's Get Info show the copyright and licence; the crate names
  its author (#1).
- The Barcode Generator loads 208 KB of JavaScript instead of 936 KB by bundling only
  the eight encoders it offers (#6).
- Installation instructions cover Homebrew and macOS 15, where right-click › Open no
  longer opens apps that are not notarised.
- Errors re-thrown by the JSON, YAML, XML, regex and PDF tools keep the original error
  as their `cause`.
- Dependencies: ESLint 10, Vitest 5, lucide-react 1, marked 18, jsdom 31 and the npm
  and Cargo minor/patch groups. js-yaml 5 (#30) and TypeScript 7 (not yet supported by
  typescript-eslint) are held back.

## [0.1.0] — 2026-11-19

First public release.

### Added

- **169 local tools** in one native macOS app (Tauri v2 + React 19 + Rust): file
  conversion, images, video, audio, PDF, QR codes and barcodes, SVG, text, developer
  utilities, files, generators, date and time, calculators, capture and OCR, clipboard.
- **Radial menu** — select files in Finder and press ⌃⌥Space for a ring of actions
  in native liquid glass; Option-drag, Quick Action, Dock and `toolbox://` deep links;
  *Create* ring (text and Markdown files, voice memos, screenshots, paste-as-file);
  watch folders.
- **Customisation** — recordable shortcuts, per-file-type rings, menu bar only mode,
  open at login.
- **Homebrew tool integration** — FFmpeg, ImageMagick, Ghostscript, Poppler, QPDF,
  Tesseract, Pandoc, LibreOffice and yt-dlp found even when the app starts from the
  Dock; PDF → Word via LibreOffice's PDF import filter.
- **The ring over full-screen apps**, as a non-activating panel.
- **Web demo** on GitHub Pages: the browser-capable tools running in the real UI.
- `npm run install:app` installs into /Applications; `npm run build:dmg` builds a
  disk image without Finder automation.
- Project infrastructure: MIT licence, CI (typecheck, lint, 3,100+ Vitest tests,
  Clippy, cargo test), CodeQL, dependency and secret scanning, Dependabot, release
  workflow that attaches a universal DMG, contribution guidelines.

### Security

- Upgraded `zip` 2 → 9 (RUSTSEC-2026-0367/0368/0369/0429/0545/0548), `tokio`, `rustix`,
  `vite`, `vitest`, `typescript-eslint` and `fast-xml-parser` to patched versions.
  Toolbox's own extraction never used the affected `extract()` APIs, but no flagged
  version remains in the dependency tree.
- Fixed exponential regex backtracking (ReDoS) found by CodeQL: pasting a crafted
  data URL into *Image from Base64*, or a crafted prologue into *XML Formatter*,
  could hang the tool.

[Unreleased]: https://github.com/Ale-Newport/swapIT/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Ale-Newport/swapIT/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Ale-Newport/swapIT/releases/tag/v0.1.0
