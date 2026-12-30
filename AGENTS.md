# AGENTS.md

Instructions for coding agents (Claude Code, Jules, Codex, ...) working on FastTail.
Human contributors: see `README.md`.

## Project

FastTail is an ultra-fast multi-stream log monitor and tail viewer written in Rust
(egui/eframe GUI, wgpu renderer first with OpenGL fallback). Single crate, library
plus binary. Maintainer: Matteo Baccan. Licence: MIT.

- `src/` engine and shared modules (`tail_engine.rs`, `file_source.rs`, `scan_job.rs`,
  `config.rs`, `i18n.rs`, `actions.rs`, `fields.rs`, ...); `src/ui/` the egui GUI
  (`app.rs`, `dock.rs`, dialogs and panes).
- `tests/integration_tests/` one test binary: `main.rs` plus one module per feature.
  New tests go in the matching feature module (or a new one registered in `main.rs`).
- `benches/` criterion-style benchmarks (`cargo bench`).
- `openspec/` specs (`specs/`) and pending change proposals (`changes/`, shipped ones
  in `changes/archive/`).
- `site/` the product site (one page, GitHub Pages through `.github/workflows/pages.yml`;
  the workflow copies `assets/` in): keep it in step with the README highlights.
- `docs/` design notes: `ui-design.md` (keep it in sync with UI changes),
  `competitor-analysis.md` (state against the competitors: ✅ done, ⬜ to do; section 8 the to-do list).
- `tests/logs/` and `fasttail.ini` in the repo root are the maintainer's local files
  (gitignored): never commit them.

## Build and test

- Toolchain: stable; MSRV in `Cargo.toml` (`rust-version`).
- `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`,
  `cargo fmt --check` must all pass (CI enforces them).
- Run **focused tests only** while working:
  `cargo test --test integration_tests <name>` or `cargo test --lib <name>`.
  Do not run the whole suite before every PR: CI runs it on Linux and Windows.
- Gate commits on the command's exit status, never on grepping its output.
- Write small, focused tests; avoid large UI-harness tests unless the change needs them.

## Code conventions

- Every `.rs` file (src, tests, benches, build scripts) starts with this header, then a
  blank line (test `basics::every_rust_file_has_the_source_header` enforces it):

  ```rust
  // FastTail -- Ultra-fast multi-stream log monitor and tail viewer.
  // Copyright (c) Matteo Baccan -- https://github.com/matteobaccan/FastTail
  // SPDX-License-Identifier: MIT
  ```

- Every user-visible string goes through `i18n::t(lang, key)` and needs a translation
  in **every** language in `src/i18n.rs` (tests check that no key is missing).
- Settings live in `fasttail.ini` via `FastTailConfig` (`src/config.rs`); a new key must
  load, save and round-trip, and older builds must be able to ignore it.
- Hot paths (scanning, filtering, rendering) must not allocate per line; the engine never
  holds whole files in RAM (block cache + streaming scans, no mmap by design).
- Do not add dependencies without a clear reason; mention any new crate in the PR.
- Match the surrounding code: naming, comment density, idioms.

## Workflow

- One change at a time: one branch, one PR, finished (CI green, merged) before the next.
- All work goes through pull requests to `main` (squash merge; the PR title becomes the
  release-notes line). Commit/PR titles use conventional style:
  `feat(scope): ...`, `fix(scope): ...`, `docs: ...`, `chore(release): x.y.z`.
- Feature work follows an OpenSpec change in `openspec/changes/<name>/`
  (`proposal.md`, `design.md`, `tasks.md`, spec deltas); tick tasks as they are done.
  Validate with `openspec validate --strict`.
- Each feature PR updates `CHANGELOG.md` (`[Unreleased]`), `README.md` and
  `docs/ui-design.md` when behaviour or UI changes.
- Bot PRs (Bolt / Palette / Sentinel, Renovate): before merging a bot branch that the
  bot touched again, check `git diff main...<branch> --stat` so a stale tree does not
  revert merged work. Close duplicates of the same fix.
- The failing `github-advanced-security` check on PRs is the Copilot Autofind job
  crashing; it is not a code finding and does not block merging.

## Release process

1. Implement the planned specs (one PR each), handle open PRs.
2. Docs audit: every `.md` (README, `docs/`, `openspec/specs`, CHANGELOG) against the
   code; archive the shipped OpenSpec changes.
3. Give the maintainer a preview build (`cargo build --release`, exe copied under a
   distinct name) and wait for their OK.
4. Release PR `chore(release): x.y.z`: version in `Cargo.toml`/`Cargo.lock`, CHANGELOG
   `[Unreleased]` renamed to `[x.y.z] - date` with compare link. Then tag `vx.y.z`:
   the release workflow builds the archives and uses the CHANGELOG section as the body.
5. After the release: refresh `docs/competitor-analysis.md` (BareTail, Tailviewer, klogg,
   lnav, LogExpert, ...) and propose the next features as OpenSpec changes.

**Nightly release (maintainer decision, 2026-09-30; stopped by the maintainer on 2026-10-24:
no nightly patch is cut until they ask again).** Every evening after 18:00 (Europe/Rome)
a patch release of the current minor is cut from `main` (`0.16.1`, `0.16.2`, ...) when something was merged since
the last tag; nothing merged, no release. Steps 1 to 3 above are skipped for it (the
maintainer tests the published build); step 4 applies (release PR, CI green, merge), with the CHANGELOG `[Unreleased]` entries
of the day as its section. The tag is automatic: `.github/workflows/release-tag.yml` tags
`vx.y.z` when the version reaches `main` and starts `build.yml` on the tag (agent
sessions cannot push tags). A minor
version is cut when a milestone of the plan is complete, or when the maintainer asks for one
after testing a preview build (0.16.0), with the full process. Work that is not ready stays out of `main` or is described in the
CHANGELOG as a preview.

Fixed decisions: release targets are Windows x86_64, Linux x86_64, Linux ARM64,
macOS ARM64 (no Windows ARM64, no macOS test job); release profile keeps thin LTO and
debug info for crash logs.

## Current state

Update this section in each release PR.

- Latest release: **0.34.6** (2026-12-30, weekly patch): flate2 1.2.0, zbus 5.19.2; the Rust 1.101 clippy lint fixed (#637); ksni 0.4 (#633) and smallvec 2 (#634) left open, they need code changes. 0.34.5 (2026-12-23, weekly patch): zip 9.10.1, notify 9.0.1, smallvec 1.16.7, lzma-rust2 0.27, sevenz-rust2 0.30. 0.34.4 (2026-12-17, weekly patch, after the maintainer tested a preview of the egui upgrade): egui / eframe 0.38.1, egui_dock 0.23, egui_commonmark 0.27 with the 0.36 look kept in `CyberTheme::apply` (spacing, button backgrounds, open-widget corners, inline code, no rubber-band scrolling), bundled emoji fonts (`egui/monochrome_emoji_fonts`) plus eframe `system_fonts`, the search pane height keyed by the panel id egui 0.38 uses (`scope_id().with(panel_id)`); sevenz-rust2 0.28, lzma-rust2 0.26.1, tar 0.4.47, ksni 0.3.9, similar 3.3.0. 0.34.3 (2026-12-09, weekly patch): serde 1.0.230, serde_json 1.0.157, memchr 2.8.4. 0.34.2 (2026-12-02, weekly patch): dependency updates (sevenz-rust2 0.27, lzma-rust2 0.26, zip 9.9.0, sysinfo 0.40.5, sha2 0.11.3, toml 1.2.3, ksni 0.3.8). 0.34.1 (2026-11-25, the first weekly patch: the maintainer decided on 2026-11-21 one release a week, cut on Wednesday morning by the scheduled task when something that reaches users was merged): dependency updates since 0.34.0 (zip 9.8.2, notify 9.0.0, sysinfo 0.40.4, regex 1.13.2, toml 1.2.2, smallvec 1.16.6), site rebuilt around screenshots and themes, README screenshots, a Marp presentation in `docs/presentation/`. 0.34.0 (2026-11-16, minor, asked by the maintainer "with everything in"): AUTOSAR DLT files as streams (`src/dlt.rs`, decoded into a spool as logfmt rows), a timeline lane per kept search, the Query tab button states, `ksni` only with the `gui` feature, Rust 1.100 lints and minimum (`rust-version = "1.100"`, maintainer decision); docs audit and site aligned with the README; `dlt-format` and `kept-search-lanes` archived. Every planned change is shipped; only `linux-tray-icon` stays open for the hand check. 0.33.1 (2026-11-09, patch asked by the maintainer): dependency updates since 0.33.0 (rfd 0.18, zip 9.5, sevenz-rust2 / lzma-rust2 0.25, pulldown-cmark 0.13.6 for two RUSTSEC advisories) and the bot PRs taken after review (archive picker Enter / Escape, disabled-button tooltips, memchr search highlights, MCP runtime file 0600). 0.33.0 (2026-10-30, minor, no preview, as 0.31.0): the long tail (Notepad++ filter files imported as rules, remote Event Log channels `eventlog://host/channel`, go from a row to the logging statement that printed it); `npp-filter-import`, `remote-event-log` and `log2src-links` archived; `dlt-format` left out (optional, not started). After 0.33.0 the maintainer asked to stop feature work and only handle user issues, checked every 12 hours. 0.32.0 (2026-10-30, minor, no preview, as 0.31.0): search and navigation (kept / named searches, next line of the row's operation, stream information, copy as excerpt, pinned and recent presets, `k8s://` sources); `named-searches`, `operation-jump`, `stream-info`, `copy-excerpt`, `preset-pinning` and `kubernetes-source` archived. 0.31.0 (2026-10-30, minor, no preview: the maintainer asked for 0.31.0 to 0.33.0 one PR at a time and checks at the end): terminal completion (merged views, filter tabs, time anchor, the whole palette with recent files, the volume row and analysis sparklines, PgUp / PgDn acceleration); `tui-merged-view`, `tui-filter-tabs`, `tui-time-anchor`, `tui-palette-completion`, `tui-charts`, `tui-page-acceleration` and `release-packages` archived; merged views and filter tabs are built and fed by `merged_stream::open_view` / `feed_views` and `filter_tab::open_tab` / `feed_tabs` in both interfaces. 0.30.0 (2026-10-29, minor, no preview: asked directly with 0.29.0): the second half of the terminal parity plan (the analysis views Statistics / Query / Patterns / Explain / Operations, remappable keys with a Keys dialog and the palette's setting toggles, the web view, the MCP server and the Plugins dialog from the terminal); `tui-analysis-tabs`, `tui-remappable-keys` and `tui-integrations` archived; the web view and MCP server state moved to `web_view` / `mcp_serve` and `mcp::Host` works on engine references. The terminal now lacks only the charts of the analysis tabs. 0.29.0 (2026-10-29, minor, no preview: the maintainer asked for 0.29.0 and 0.30.0 directly, one PR at a time): the first half of the terminal parity plan (time delta column and time display, search results / range / export / Copy as shown / bookmark report, rule sets and rule walking, Log formats dialog, editor presets and Open in FastTail, filter expressions, compare and scratchpad); `tui-time-columns`, `tui-output`, `tui-rules-and-formats` and `tui-compare-scratchpad` archived; the HTML writer, the formats editor state and the scratchpad state moved out of `src/ui/` (`export_html`, `log_format_edit`, `scratchpad`) so the terminal-only build has them. 0.28.1 (2026-10-29, patch asked by the maintainer): the terminal parity of the 0.28.0 features (Go to piece and `~` piece marks, clipboard Append in both palettes, the `rotations` and `pin_time_column` settings in the terminal); `docs/competitor-analysis.md` rewritten as a state (✅ done, ⬜ to do). 0.28.0 (2026-10-29, minor, no preview: the maintainer asked for the release directly): the "from the log to the work" milestone (source locations opened in the editor, rotated files as one stream, values with units, pinned columns, the clipboard as a stream, `--print --output json|logfmt|csv|template`); the six changes archived; bot updates taken in #517 (sysinfo 0.40, sha2, Pages actions, wildcard fast path, archive double-click). 0.27.0 (2026-10-28, minor, after the maintainer's OK on the preview): the integrations milestone from the backlog (web view, remappable shortcuts, operations timeline, MCP server for AI assistants, plugins); operation-timeline, remappable-shortcuts, web-ui, mcp-server and plugin-api archived. 0.26.1 (2026-10-24, patch asked by the maintainer): field sparkline row in the terminal (field-sparkline, completed and archived): p in the [Fields...] list plots a field at the bottom of the stream window. 0.26.0 (2026-10-24, minor, no preview: the maintainer checks 0.24.0 to 0.26.0 now): the Event Log and terminal search milestone (Windows Event Log channels and .evtx files as streams, Search all streams in the terminal); windows-event-log and tui-find-all archived, their hand checks left to the maintainer. 0.25.0 (2026-10-24, minor, no preview: checked with 0.26.0): the patterns and analysis milestone (Patterns tab, Explain a spike, fields plotted over the timeline); pattern-grouping and spike-explanation archived, field-sparkline kept open for its terminal row. 0.24.0 (2026-10-24, minor, preview given; the maintainer checks 0.24.0 to 0.26.0 together after 0.26.0): the queries and statistics milestone (field statistics, regex and multi-line search, the Query tab); the three changes archived. 0.23.1 (2026-10-23, nightly): field statistics tab (`field-statistics`, first change of the 0.24.0 plan): top values of a field or regex capture, per-level counts, percentiles, chart per time slice, click to filter. 0.23.0 (2026-10-23, minor, after the maintainer's OK on the preview 0.22.1): the remote and system sources milestone (journald / Docker, SSH files, network listener, OTLP receiver, rule notifications, Windows debug output); the six changes archived. 0.22.1 (2026-10-23, nightly): the six 0.23.0 changes, code complete: system sources (journald://, docker://), remote files over SSH (ssh://), network listener (tcp/udp/syslog), OTLP/HTTP logs receiver, desktop notifications from rules, Windows debug output (dbwin://); the minor waits for the preview. 0.22.0 (2026-10-23, minor, after the maintainer's OK on the preview 0.21.10): the time and formats milestone (merged timeline, log formats, boolean filter expressions, out-of-order lines, split, CSV / HTML export); the six changes archived. 0.21.10 (2026-10-22, nightly): export as CSV or HTML (`export-formats`); the six 0.22.0 changes are code complete, the minor waits for the preview. 0.21.9 (2026-10-22, nightly): split a file by lines, size or time (`split-log`). 0.21.8 (2026-10-22, nightly): lines whose timestamp goes back marked, counted and walked (`out-of-order-lines`). 0.21.7 (2026-10-22, nightly): filter expressions in the window: ƒx toggle, global filter and presets (`boolean-filter-expressions` code complete). 0.21.6 (2026-10-22, nightly): boolean filter expressions: engine, sessions, `--filter-expr` (first part of `boolean-filter-expressions`). 0.21.5 (2026-10-22, nightly): Log formats dialog with live preview (`custom-log-formats` code complete; archived after the 0.22.0 preview). 0.21.4 (2026-10-22, nightly): entry start pattern of a log format (`custom-log-formats` part 2). 0.21.3 (2026-10-22, nightly): named log formats (format files, timestamp formats, detection; first part of `custom-log-formats`). 0.21.2 (2026-10-22, nightly): merged views saved in the workspace and sessions (`merged-timeline-view` task 3.2; the change waits for the 0.22.0 preview). 0.21.1 (2026-10-22, nightly): merged timeline view of several streams by timestamp (`merged-timeline-view`, first change of the 0.22.0 plan; saving the view follows). 0.21.0 (2026-10-22, minor, after the maintainer's OK on the preview): the structured data milestone (open at a line, hide lines, Linux tray icon, folder sources, field filter terms and column view, CSV / TSV tables); `structured-field-terms` and `tabular-files` archived. 0.20.28 (2026-10-22, nightly): CSV / TSV files open in the column view (maintainer decision), `fields_view=false` kept when turned off. 0.20.27 (2026-10-22, nightly): CSV records over several lines on one row in the column view (`tabular-files` code complete; the six 0.21.0 changes are in, the minor waits for the preview). 0.20.26 (2026-10-22, nightly): column view of the fields in the terminal interface (`C`, `[x] Columns`, `[Fields...]`), `tabular-files` task 2.2. 0.20.25 (2026-10-22, nightly): CSV / TSV files as tables (delimited field parser, header detection, `csv_separator=` / `csv_header=`), first part of `tabular-files`. 0.20.24 (2026-10-22, nightly): column view: the message column wraps with wrap on, character selection inside one cell (`structured-field-terms` code complete; archived after the 0.21.0 preview). 0.20.23 (2026-10-22, nightly): search hits and rule colours inside the column view cells, Copy as shown as tab-separated cells (`structured-field-terms` tasks 3.1-3.3). 0.20.22 (2026-10-22, nightly): level and time read from the fields of structured lines (`level`/`severity`, `ts`/`@timestamp`), second group of `structured-field-terms`. 0.20.21 (2026-10-22, nightly): field filter terms (`status>=500`, `level=error|fatal`, `user~=bot`) on streams with a field parser, first group of `structured-field-terms`. 0.20.20 (2026-10-22, nightly): folder sources: Open folder dialog, several patterns and subfolders for pattern streams, Open all folder groups with auto-open of new files, `--all`, file removed state; `folder-source` archived (preview of the dialog with 0.21.0). 0.20.19 (2026-10-22, nightly): tray icon on Linux (StatusNotifierItem through `ksni`; KDE, Xfce, GNOME with AppIndicator), `linux-tray-icon` kept open for the hand check. 0.20.18 (2026-10-22, nightly): hide lines by hand (`Ctrl+H`, `H` in the terminal; `hide-lines` archived, second change of the 0.21.0 plan). 0.20.17 (2026-10-21, nightly): open a file at a line (`app.log:1204`, `--line N`, `--print --line`; `open-at-line` archived, the first change of the 0.21.0 plan), README install / upgrade / remove table. 0.20.16 (2026-10-21, nightly): universal macOS disk image and Intel archive; tooltips on the disabled HEX column buttons (#378), rule set handle check (#377); `release-packages` group 4 done. 0.20.15 (2026-10-21, nightly): per-user Windows installer (`.msi`, WiX v5), install-tested in the release job; `release-packages` group 3 done. 0.20.14 (2026-10-21, nightly): Linux packages: `.deb`, `.rpm` and AppImage for x86_64 and ARM64, install-tested in the release job; `release-packages` group 2 done. 0.20.13 (2026-10-21, nightly): the view mode is a drop-down of the usable modes (`view-mode-select`, archived), the help window wraps and can be made narrow. 0.20.12 (2026-10-21, nightly): new application icon (the logo's hexagon emblem, `assets/icon.svg`, rendered by `packaging/icons/render.py`), Linux desktop entry, Linux builds on Ubuntu 22.04 (glibc 2.35 floor); `release-packages` group 1 done. 0.20.11 (2026-10-21, nightly): configurable level detection window (`level_detect_bytes`, per-stream `level_bytes`, `--level-bytes`); `level-detect-window` archived. 0.20.10 (2026-10-21, nightly): Settings and Keys dialogs of the terminal move, resize and close with `[x]`; `tui-movable-dialogs` archived. 0.20.9 (2026-10-21, nightly): cursor line and first column (`Ln` / `Col`) in the terminal window border; `tui-cursor-position` archived. 0.20.8 (2026-10-21, nightly): Follow and Auto-update (formerly Monitor) as check boxes in the window and the terminal; `clearer-stream-toggles` archived. 0.20.7 (2026-10-21, nightly): faster timestamp detection, small GUI control fixes, HTML entity fix, `lzma-rust2` 0.23 with `sevenz-rust2` 0.24.1; `disassembly-view` archived. 0.20.6 (2026-10-16, nightly): tooltips on the archive picker headers and
  on the disabled Stop / Export buttons, `arboard` 3.7.0, `zip` 9.0.4 (egui 0.37, Renovate
  #330 / #335, still open: it needs code changes and a preview). 0.20.5 (2026-10-14):
  Bookmark report (all streams) disabled with
  no stream open, `zip` 9.0.3. 0.20.4 (2026-10-13): `zip` 9.0.2 and `rodio` 0.23. 0.20.3
  (2026-10-12, nightly): dependency updates (`sevenz-rust2` 0.24
  with `lzma-rust2` 0.22, `ruzstd`, `serde_json`). 0.20.2 (2026-10-11): SIMD byte search in the HEX view, tooltips
  on two disabled GUI controls, `zip` 9 and lockfile updates, taken from the bot PRs after a
  review (the duplicates and the changes without a measurable gain were closed). 0.20.1
  brought the ASM view (`disassembly-view`, `src/disasm.rs`, dependency `iced-x86`) and the
  fix of issue #161; 0.20.0 made the terminal interface complete.
- Next: no feature work planned: user issues, PRs and the CI of `main`, checked weekly by the
  scheduled task on Wednesday morning (08:41 Europe/Rome), which also cuts the weekly patch
  release when something that reaches users was merged (maintainer decision, 2026-11-21).
  When the session's work branch holds an open PR (a draft waiting for a preview, for
  example), the release PR goes on a separate branch `claude/release-x.y.z` (maintainer
  decision, 2026-12-17). Hand checks left to the maintainer: real `.dlt` traces and the kept-search lanes (0.34.0), the 0.31.0 to 0.33.0 features (merged views and the palette in a real terminal, kept
  searches, `k8s://` with a real cluster, a real Notepad++ filter file, a remote Event Log in a
  domain, log2src on a real project), the 0.29.0
  and 0.30.0 terminal features in a real terminal (export, the formats dialog, compare, the
  scratchpad shared with the window, the analysis views, remapped keys, the web view, an
  MCP client and plugins from the terminal), the 0.28.0 features in a real session
  (the clipboard in the window and the terminal, sideways scrolling with pinned columns,
  rotated files on Windows, an editor opened from a source location), an MCP client
  (Claude Desktop / Code), the Plugins windows and source plugins on Windows, the web view
  in a browser. egui 0.38 shipped in 0.34.4 (#622); a later egui upgrade: compare the resolved `Style` of the theme against the previous version and check panels that store state by id.
- 0.33.0 shipped (the long tail): `npp-filter-import`, `remote-event-log` and
  `log2src-links` archived (2026-10-30); `dlt-format` not done.
- 0.32.0 shipped (search and navigation): its six changes archived (2026-10-30); the
  timeline lanes of kept searches are left for later.
- 0.31.0 shipped (terminal completion): the six `tui-*` changes of its plan and
  `release-packages` archived (2026-10-30); installing the `.msi` and a Linux package from
  the release page is left to the maintainer.
- 0.30.0 shipped (terminal parity, second half): `tui-analysis-tabs`,
  `tui-remappable-keys` and `tui-integrations` archived (2026-10-29).
- 0.29.0 shipped (terminal parity, first half): `tui-time-columns`, `tui-output`,
  `tui-rules-and-formats` and `tui-compare-scratchpad` archived (2026-10-29).
- 0.28.0 shipped: `source-links`, `rotated-files`, `field-units`, `column-pinning`,
  `clipboard-stream` and `print-output-formats` archived (2026-10-29).
- 0.27.0 shipped (the backlog, asked by the maintainer on 2026-10-28): `operation-timeline`,
  `remappable-shortcuts`, `web-ui`, `mcp-server` and `plugin-api` archived. Local Windows
  preview builds: the GUI binary needs `RUSTFLAGS="-C link-arg=-Wl,--allow-multiple-definition"`
  with mingw (duplicate `__imp_` import stubs from std's raw-dylib and windows-sys); the
  release builds use MSVC and are not affected.
- 0.26.0 shipped (Event Log and terminal search): `windows-event-log` and `tui-find-all`
  archived; the Event Log hand check on Windows (task 5.1: Application, System,
  PowerShell Operational, Security refused, a 50 MB `.evtx`) is left to the maintainer.
- 0.25.0 shipped (patterns and analysis): `pattern-grouping` and `spike-explanation`
  archived; `field-sparkline` was completed after 0.26.0 (its terminal sparkline row, asked
  by the maintainer on 2026-10-24, the last row of the stream window) and archived;
  shipped in 0.26.1.
- 0.24.0 shipped (queries and statistics): `field-statistics`, `cross-line-regex` and
  `query-language` archived.
- 0.23.0 shipped (remote and system sources): `system-sources`, `ssh-sources`,
  `network-listener`, `otlp-receiver`, `rule-notifications` and `debug-output-capture`
  archived; their hand checks (real journald / Docker / Podman, SSH servers, rsyslog,
  OTel exporters, Windows toasts, DebugView) are left to the maintainer.
- 0.22.0 shipped (time and formats): `merged-timeline-view`, `custom-log-formats`,
  `boolean-filter-expressions`, `out-of-order-lines`, `split-log` and `export-formats` archived.
- Done (archived with 0.31.0): `openspec/changes/release-packages/` (deb, rpm,
  AppImage, MSI, dmg, one PR per task group, each validated with a `workflow_dispatch`
  build of `build.yml` on its branch before merging; task 5.0, the downloads grid, group 1, icons, desktop entry and the glibc 2.35 floor, group 2, the Linux packages, group 3, the Windows MSI, and group 4, the macOS disk image, are done; group 5, docs and the release check, is left).
- The four nightly patches requested on 2026-10-06 shipped: `clearer-stream-toggles` (0.20.8),
  `tui-cursor-position` (0.20.9), `tui-movable-dialogs` (0.20.10), `level-detect-window`
  (0.20.11).
- 0.21.0 shipped (structured data): `open-at-line`, `hide-lines`, `folder-source`,
  `structured-field-terms` and `tabular-files` archived; `linux-tray-icon` stays open until
  the maintainer checks it on KDE and GNOME (task 2.1).
- Then, re-planned on 2026-10-06 to about one large, two medium and three small changes
  per minor: **0.21.0** structured data (`tabular-files` with the terminal column view,
  `structured-field-terms`, `folder-source`, `linux-tray-icon`, `open-at-line`,
  `hide-lines`), **0.22.0** time and formats, **0.23.0** remote and system sources,
  **0.24.0** queries and statistics, **0.25.0** patterns and analysis, **0.26.0**
  Event Log and terminal search (0.26.0 and 0.27.0 merged on 2026-10-24); see
  `docs/competitor-analysis.md` section 8.
  The backlog of 2026-10-24 (`web-ui`, `plugin-api`, `remappable-shortcuts`,
  `mcp-server`, `operation-timeline`) shipped in 0.27.0; it is empty now.

### Handover notes (2026-10-05, 0.20.1)

- No open PRs. `main` holds everything; the 0.20.1 release PR is the last change, then the
  post-release archive of `disassembly-view` (task 6.3).
- Not checked by hand yet: the #161 fix on Windows (minimise with a rule that has a sound)
  and the ASM view on real executables (preview `target/fasttail-asm-preview.exe`).
- Merge only after every check passed: on 2026-10-05 a merge that did not wait for green
  let a `cargo fmt` failure reach `main` (fixed by #273).
- The terminal code is in `src/tui/` (`app.rs` state, keys, mouse, drawing and tests;
  `bars.rs`, `dock.rs`, `mouse.rs`, `keys.rs`, `form.rs`, `browser.rs`, `settings.rs`,
  `rules.rs`, `presets.rs`, `global.rs`, `tools.rs`, `palette.rs`, `json.rs`); its texts in
  `src/i18n_tui.rs` (`tx` / `txf` / `en`, keyed by the English;
  `every_terminal_text_is_translated` fails on a text without its row). The guide is
  `docs/tui.md`.
- Not checked by hand: Linux in a terminal and over SSH (CI builds and tests it).
- TUI testing: `cargo test --no-default-features --features tui --lib` (about 530 tests)
  and `cargo clippy --no-default-features --features tui --all-targets -- -D warnings` on
  top of the usual checks.
- Preview build for the maintainer:
  1. `cargo build --release --no-default-features --features tui --bin fasttail-tui --target x86_64-pc-windows-gnu`
  2. `x86_64-w64-mingw32-strip`
  3. Send the exe.
- Open questions for the maintainer, not yet answered:
  - PgUp / PgDn acceleration while the key is held. Today queued presses are already
    drawn once, so the limit is the key-repeat rate.
  - Search all streams in the terminal: answered, shipped in 0.26.0 (`tui-find-all`).
- The nightly routine (claude.ai Routines, 18:10 Europe/Rome; deleted on 2026-10-24 with the stop) fired into the session that
  created it. A session started elsewhere follows the rule above by hand if the routine
  did not run.

## For Claude Code sessions with the maintainer

- Talk to the maintainer in Italian; code, comments, commits, PRs and docs stay in English.
- Authorized without asking: running tests, opening PRs, rebasing, pushing branches,
  merging green PRs (own ones included), cutting a release after the preview OK, starting
  the next implementation round. Ask before destructive or unusual actions.
- Implement specs directly on a branch in the main checkout (no worktrees, no parallel
  agent waves); use a separate review agent only for big features.
