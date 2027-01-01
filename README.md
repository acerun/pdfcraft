# PdfCraft (Review Fork)

A customized desktop fork of [PdfCraft](https://github.com/storytold/pdfcraft) by the ArtCraft team, focused on fast technical-document reading, annotation review, and SMB Shared Review (compatible with Acrobat shared-review workflows).

- **Upstream:** [github.com/storytold/pdfcraft](https://github.com/storytold/pdfcraft) (see [README.upstream.md](README.upstream.md) for the full upstream showcase and documentation)
- **Version scheme:** `<upstream>-review.<n>` (current: `0.23.1-review.4`)
- **License:** `MIT OR Apache-2.0` (code). Note: ArtCraft brand marks in `docs/brand/` are trademarks of the ArtCraft Team under `docs/brand/LICENSE-brand.txt` and are omitted from this fork's UI and README.

---

## What This Fork Adds

### SMB Shared Review (Compatible with Acrobat Shared-Review Workflows)
- Full SMB Shared Review sync & publish integration across `xfdf`, `engine`, `automation`, and `ui-egui`.
- Inline Shared Review sync card inside the Comments panel plus quick **Sync comments** / **Publish** actions in the Comments header.
- Safe `Collab` JavaScript stub (`crates/js`) so shared-review document scripts load cleanly.

### Read & Comment Review Performance Overhaul
- Layered comment editing with incremental save (`uses_layered_comments`, `EditImpact`).
- Generation-cached UI projections (`DocUiIndex`, `CachedComments`, `CachedBookmarks`, `CachedSearchResults`) avoiding per-frame O(N) scans.
- Off-thread `SearchCoordinator` with a compact `SearchIndex` and watermark-aware cache keys.
- `SharedDecodeCache`, `vello_cpu` glyph outline caching, and sharp discrete-wheel scrolling (`PREVIEW_MAX_SIDE = 1280`) with fast-scroll settle wakeups.

### Reading & Review Workspace UX
- **Review dock layout**: Bookmarks docked left (`280pt`, rail-free), Comments docked right (`320pt`), Tools initially closed, empty column headers hidden.
- **Bookmarks Follow current page**: `bookmark.follow_page` toggle with cached `OutlineFollowIndex`, auto-expanding collapsed ancestors and revealing the active section.
- **Persistent floating review toolbar**: 1-click tools for Note, Highlight, Underline, Strikethrough, Replace text, Insert text, Text box, and Draw/Shapes, with saved dock/floating position across restarts.
- **Watermark visibility toggle**: `view.watermarks` button in the mode bar (hidden by default) suppressing watermark annotations, marked content, OCGs, Form XObjects, and untagged diagonal translucent/light-tinted text across rendering, text copy-paste, and search.
- **Visual comment filter**: chip-and-swatch filter popover with Euclidean RGB (`<= 16`) color swatch clustering and suppressed redundant floating speech-bubble icons.
- **Navigation & Search polish**: virtualized wheel scrolling in the Search sidebar, `Enter`/`Shift+Enter` and Prev/Next match stepping, `Ctrl+Shift+F` selection prefill, zoom-preserving horizontal centering on search/bookmark/link jumps, and Mouse Back/Forward (`Extra1`/`Extra2`) + `Alt+Left`/`Alt+Right` history navigation.
- **Distinct active document tab**: recessed `SurfaceKind::Background` title bar and split-pane tab strip with an elevated, accent-framed active tab, 3pt top accent bar (bottom group-coloured bar inside tab groups), and accent-tinted document icon in both light and dark themes.
- **Clean local desktop defaults**: official update checks and upstream community welcome chrome disabled; **Help ▸ About** displays the fork version, plain-text upstream attribution, and a brief fork summary.

---

## Building

### Prerequisites
- Rust toolchain matching `rust-version` in `Cargo.toml` (`1.95+`)
- Windows MSVC build tools (for native Windows x64 builds)

### Self-Contained Windows x64 Build (`[profile.dist]`)

Produces a standalone `target/x86_64-pc-windows-msvc/dist/pdfcraft.exe` with static CRT (no VC++ redistributable required), `opt-level = 3` on 32 hot-path rendering/review crates, ThinLTO, and stripped symbols:

```powershell
Get-Process pdfcraft -ErrorAction SilentlyContinue | Stop-Process -Force
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static -C link-arg=/OPT:REF -C link-arg=/OPT:ICF'
$env:PDFCRAFT_REQUIRE_WINRES = '1'
cargo build --profile dist --locked -p pdfcraft --target x86_64-pc-windows-msvc
```

### Versioning & Checks

Bump the fork version cleanly across `Cargo.toml` and `Cargo.lock`:

```powershell
cargo xtask version set 0.23.1-review.1
```

Run targeted review UI checks:

```powershell
cargo fmt --check
cargo clippy -p pdfcraft-ui-egui -p pdfcraft -- -D warnings
cargo test -p pdfcraft-ui-egui --lib -- about comments_filter side_panels icons
cargo test -p pdfcraft-ui-egui --test it -- links:: shared_review:: comments::comments_header_keeps_replies_visible_and_searches_from_its_first_action search_position::every_match_is_shown_after_zooming
```

---

## Attribution & License

This repository is a derivative work based on [PdfCraft](https://github.com/storytold/pdfcraft) by the ArtCraft team and its contributors, licensed under **MIT OR Apache-2.0** (see [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE), [NOTICE](NOTICE), and [ATTRIBUTION.md](ATTRIBUTION.md)).

For full upstream feature documentation, screenshots, and architecture notes, see [README.upstream.md](README.upstream.md).

---

*Adobe and Acrobat are registered trademarks of Adobe Inc. This project is an independent open-source fork and is not affiliated with or endorsed by Adobe.*
