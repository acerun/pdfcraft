# Agent Guide — PdfCraft (Review Fork)

This repository (`acerun/pdfcraft`) is a customized fork of [storytold/pdfcraft](https://github.com/storytold/pdfcraft) focused on fast technical-document reading, comment review, and Adobe-compatible SMB Shared Review workflows.

Upstream Craft organization rules are archived in [AGENTS.upstream.md](AGENTS.upstream.md) for reference.

## Core Rules

1. **Fork identity & versioning**: Use SemVer prerelease tags `<upstream>-review.<n>` (e.g. `0.23.1-review.1`) via `cargo xtask version set <ver>` so `Cargo.toml`, `Cargo.lock`, `--version`, Windows PE `VERSIONINFO`, and Help ▸ About stay in sync.
2. **Trademark & license compliance**: Code is `MIT OR Apache-2.0`. ArtCraft brand assets in `docs/brand/` are trademarks under `docs/brand/LICENSE-brand.txt` — do not display ArtCraft trademark SVGs in fork UI or `README.md`; credit upstream PdfCraft by the ArtCraft team in plain text. Keep clean-room discipline (never copy proprietary code/assets or read GPL/LGPL/AGPL source).
3. **Code quality & safety**:
   - Workspace sets `unsafe_code = "forbid"` — no module may allow `unsafe`.
   - Fix clippy warnings directly instead of adding `#[allow(...)]`; non-test code should not panic; use `chrono` for calendar/UTC math.
   - User-facing text goes through `tl!(...)` with English as the key.
   - Never present unsupported/partial behavior as success.
4. **Tests & upstream compatibility**:
   - Never delete, weaken, `#[ignore]`, or skip existing tests to make a check pass.
   - Keep `PdfCraftApp` and `DocView` struct defaults upstream-compatible; apply fork-specific defaults in `apps/pdfcraft/src/main.rs` before `app.apply_settings(...)`.
   - Add regression tests for bug fixes and new fork behavior.
5. **Irreversible actions**: Ask the operator before force-pushing, deleting branches/tags, or publishing releases unless explicitly requested in the current task.
6. **Secrets & hygiene**: Never commit secrets, personal credentials, scratch files, or agent tool directories (`.claude/`, `.cursor/`).

## Layout

- `crates/`: one crate per concern, in layers. Nothing below the UI layer depends on `egui`, `winit`, `eframe`, or `rfd`; `cos`, `filters`, `crypt`, and `arlington` stay standalone. `crates/ui-egui` is the UI; `crates/engine` and `crates/automation` hold shared commands and tools.
- `vendor/`: vendored, locally patched crates wired via root `[patch]` in `Cargo.toml` — `vendor/craft-libs/crates/{pdf,pages,host,ui-contract,ui-panels,ui-canvas,review,text}`, `vendor/craft-libs/vendor/{hayro,hayro-interpret,hayro-syntax}`, `vendor/lopdf`, `vendor/vello_common`, `vendor/vello_cpu`, and `vendor/edit-session`. Always edit these vendored paths (never `~/.cargo/git/checkouts/`) when changing framework, renderer, or docking behavior.
- `apps/`: `apps/pdfcraft` (desktop GUI), `apps/pdfcraft-cli` (CLI + MCP), `apps/pdfcraft-ocr-worker`, `apps/pdfcraft-web`.
- `xtask/`: workspace checks and version management (`cargo xtask version`, `assets`, `parity`, `layers`, `wasm`, `ci`).
- `README.upstream.md` / `AGENTS.upstream.md`: archived upstream documentation for reference.

## Build & Distribution

- **Self-contained Windows x64 build (`[profile.dist]`)**: always use target-scoped `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS` with `--target x86_64-pc-windows-msvc` (never global `RUSTFLAGS`, which forces host proc-macros/build scripts to rebuild and invalidates caches):
  ```powershell
  Get-Process pdfcraft -ErrorAction SilentlyContinue | Stop-Process -Force
  $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static -C link-arg=/OPT:REF -C link-arg=/OPT:ICF'
  $env:PDFCRAFT_REQUIRE_WINRES = '1'
  cargo build --profile dist --locked -p pdfcraft --target x86_64-pc-windows-msvc
  ```
- **Output & cache hygiene**: produces a standalone GUI binary at `target/x86_64-pc-windows-msvc/dist/pdfcraft.exe` (~134 MiB, zero `VCRUNTIME140.dll` / VC++ redistributable dependencies, no `.pdb` needed). Keep `target/x86_64-pc-windows-msvc/dist` and `target/dist` for fast incremental rebuilds; stop any running `pdfcraft.exe` before linking to avoid `LNK1104`.
- **Profile invariants**: `[profile.dist]` compiles cold UI/format crates with `opt-level = "s"` while pinning 32 Read & Comment Review hot-path crates (`hayro*`, `vello_*`, `flate2`/`zlib-rs`, `pdfcraft-render`/`cos`/`filters`/`engine`, `craft-pdf`/`pages`/`text`/`review`, `egui`/`epaint`, `skrifa`, `rayon`, etc.) to `opt-level = 3`, with `lto = "thin"`, `codegen-units = 1` (`pdfcraft-ui-egui` alone uses 16, to keep `rustc` near 3.5 GB on 16 GB hosts), `strip = "symbols"`, `debug = false`.
  - **Do NOT set `panic = "abort"`**: `crates/engine/src/doc_state.rs` and `crates/ui-egui/src/frame_guard.rs` rely on `catch_unwind`.
  - **Do NOT use `lto = "fat"`** on 16 GB hosts: fat LTO allocates >12 GB private RAM and thrashes the pagefile.
  - **Do NOT pack with UPX**: triggers corporate AV false positives and slows cold start.
- **Portable zip & GitLab Release publishing**:
  - Package `target/x86_64-pc-windows-msvc/dist/pdfcraft-<ver>-windows-x86_64.zip` containing `pdfcraft.exe`, `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, and `README.md`.
  - After pushing the annotated tag `v<ver>`, publish the zip to the configured GitLab remote via the global `gitlab` skill (`gl_cli.py publish-release`), which auto-detects the GitLab push URL from `git remote -v`, streams the zip to Generic Package Registry (`pdfcraft @ <ver>`), attaches a browser-session download link (`/-/package_files/<id>/download`) with `direct_asset_path` (`/-/releases/v<ver>/downloads/<filename>`), pulls notes from the annotated tag, and appends SHA-256 checksums. Always run `--dry-run` and confirm before publishing (Rule 5); keep the personal PAT in `~/.config/gitlab/.env`, never in the repo:
    ```powershell
    python "<gitlab-skill>/scripts/gl_cli.py" publish-release --tag v<ver> --file "target/x86_64-pc-windows-msvc/dist/pdfcraft-<ver>-windows-x86_64.zip" --replace-package --dry-run
    ```

## Checks

For crates you change: `cargo fmt --check`, `cargo clippy -p <crate> -- -D warnings`, `cargo test -p <crate>`. Fast targeted checks for desktop review UI changes:
- `cargo test -p pdfcraft-ui-egui --lib -- about comments_filter side_panels icons`
- `cargo test -p pdfcraft-ui-egui --test it -- links:: shared_review:: comments::comments_header_keeps_replies_visible_and_searches_from_its_first_action search_position::every_match_is_shown_after_zooming`
- `cargo test -p xtask -- version`
- `cargo test -p pdfcraft-cli --test it -- version_resource`
- Note: when `../craft-fonts` is absent locally, `editing::format_panel_shows_selection_size_and_updates_after_font_applied` fails with `Loading fonts…` vs `Helvetica` (pre-existing environment dependency, not a regression).

## Conventions

- **Desktop review fork flags & test compatibility**: `PdfCraftApp` exposes `updates_enabled` (default `true`), `show_brand_welcome` (default `true`), `review_layout_default` (default `false`), `hide_watermarks_default` (default `false`), and `about_fork_note` (default `None`); `DocView` exposes `keep_horizontal_on_search` (default `false`, initialized from `review_layout_default`). `apps/pdfcraft/src/main.rs` sets `updates_enabled = false`, `show_brand_welcome = false`, `review_layout_default = true`, `hide_watermarks_default = true`, and `about_fork_note = Some(...)` **before** `app.apply_settings(...)`.
- **Review workspace & UI conventions**:
  - Default review dock (`side_panels::review_workspace`): Bookmarks docked left (`280pt`, rail-free via `Permissions::ALL.collapses(false).shares_column(false)`, header includes `Follow current page` (`bookmark.follow_page`, icon `"sampler"`) which auto-expands collapsed ancestors and highlights/reveals the current page's bookmark via cached `OutlineFollowIndex`), Comments docked right (`320pt`), `All tools` initially closed, and `DockColumnBar::Hidden` set via `RootEnv::values` (`craft-ui-panels`) to eliminate empty top column bars.
  - Titled dock headers (`vendor/craft-libs/crates/ui-panels/src/docking/group.rs`): `Close` (`×`) lives in `HeaderEdge::End` separated from `Panel menu` / `More options` (`…`) by `>=14pt` plus a vertical divider, vertically centred.
  - Comment, Watermark & Navigation UX: Shared Review sync card sits inside the Comments panel alongside header quick `Sync comments` / `Publish` buttons; `AnnotationOverlay::markers(false)` suppresses extra floating yellow speech-bubble icons; `comments_filter.rs` renders the chip-and-swatch filter popover with Euclidean RGB distance `<= 16` swatch clustering; the mode bar places a `Show watermarks` (`view.watermarks`, icon `"stamp"`) toggle beside `Bookmarks` (hiding watermark annotations, marked content, OCGs, Form XObjects, and untagged diagonal translucent/light-tinted text from rendering, text extraction, and search); the floating review Toolbar (`hotbar.rs`, `REVIEW_COMMENT_SLOTS`) exposes direct 1-click buttons for Note, Highlight, Underline, Strikethrough, Replace text, Insert text (`comment.caret`, icon `"text-cursor-input"`), Text box, and Draw/Shapes with persisted placement; `DocView::reveal_rect_vertical`, `go_to_dest` (zoom-preserving `/XYZ`), and `keep_horizontal_on_search` use `at.x = f64::NAN` to keep zoomed centred pages horizontally steady; `app/keys.rs` maps Mouse Back/Forward (`PointerButton::Extra1`/`Extra2`) to `view.previous_view`/`view.next_view`, and `ui-contract` `keeps_arrow_mods` lets `Alt+Left`/`Alt+Right` fire even when the PDF canvas holds focus; `crates/js` provides a safe `Collab` stub for Adobe Shared Review document scripts.
  - `egui` 0.37 galley tinting: pass `Color32::PLACEHOLDER` (not `Color32::WHITE`) when laying out text whose colour is supplied to `painter.galley(pos, galley, color)`.
- **Read & Comment Review performance invariants**: preserve layered comment editing and incremental save (`uses_layered_comments`, `EditImpact`), generation-cached panel projections (`DocUiIndex`, `CachedComments`, `CachedBookmarks`, `CachedSearchResults`), off-thread `SearchCoordinator` + compact `SearchIndex`, `SharedDecodeCache`, `vello_cpu` glyph outline caching, and fast-scroll settle wakeups (`craft-pages` `motion.rs`, `PREVIEW_MAX_SIDE = 1280`). Never introduce per-frame O(N) scans over annotations, outline trees, or pages in `crates/ui-egui`.
- **Automation & security**: MCP (`pdfcraft-cli mcp`) requires `--automation-read-root` and `--automation-write-root`; the UI control channel stays opt-in and loopback-only with token authentication.
