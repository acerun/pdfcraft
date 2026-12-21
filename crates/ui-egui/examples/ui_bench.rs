//! Headless UI-thread frame benchmark for PdfCraft's read + shared-review workflow.
//!
//! ```text
//! cargo run --release -p pdfcraft-ui-egui --example ui_bench -- --review-pdf <path> [--rm-pdf <path>] [--barriers]
//! ```
//!
//! Measures true UI-thread frame times (`Instant::now()` around each `egui_kittest::Harness::step()`)
//! across deterministic scenarios (idle, hover sweep, fast scroll, Ctrl+wheel zoom sweep, and
//! Ctrl+F typing) with reviewer identity configured and both Bookmarks (left) and Comments (right)
//! panels open. Emits optional `MARK <label>` stdin-synchronized barriers for external RSS sampling
//! and a single final `BENCH_JSON:{...}` line on stdout.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use craft::behavior::Axis;
use craft::behavior::dock::{Column, DockEdge, Floating, Group, Layout, Node, PanelState, SplitSize, Workspace};
use craft::host::target::ShellInfo;
use craft::ui::InstallSpec;
use craft::ui::shell::embed;
use craft::window::system::NoWindows;
use egui_kittest::Harness;
use pdfcraft_render::OutlineItem;
use pdfcraft_ui_egui::PdfCraftApp;
use pdfcraft_ui_egui::fonts::ui_fonts;
use pdfcraft_ui_egui::i18n::Lang;
use pdfcraft_ui_egui::side_panels::PanelId;
use serde::Serialize;

const VIEWPORT_WIDTH: f32 = 1440.0;
const VIEWPORT_HEIGHT: f32 = 900.0;
const PIXELS_PER_POINT: f32 = 2.0;
const STEP_DT_SECS: f32 = 1.0 / 60.0;
const MAX_WARMUP: Duration = Duration::from_secs(10);

const IDLE_FRAMES: usize = 15;
const HOVER_FRAMES: usize = 30;
const HOVER_PAGE_FRAMES: usize = 18;
const SCROLL_FRAMES: usize = 45;
const ZOOM_FRAMES: usize = 30;
const FIND_QUERY: &str = "clock";

const REVIEWER_AUTHOR: &str = "Me Reviewer";
const REVIEWER_EMAIL: &str = "me.reviewer@example.com";

struct Args {
    review_pdf: Option<String>,
    rm_pdf: Option<String>,
    cycle_tabs: Vec<String>,
    barriers: bool,
}

#[derive(Clone, Serialize)]
struct FrameStats {
    frames: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    min_ms: f64,
    total_ms: f64,
}

#[derive(Clone, Serialize)]
struct ScenarioMetrics {
    idle: FrameStats,
    hover_sweep: FrameStats,
    fast_scroll: FrameStats,
    zoom_sweep: FrameStats,
    find_typing: FrameStats,
}

#[derive(Serialize)]
struct DocBenchReport {
    path: String,
    file_bytes: usize,
    open_ms: f64,
    warmup_ms: f64,
    warmup_frames: usize,
    render_pending_after_warmup: bool,
    doc_pages: usize,
    doc_annotations: usize,
    doc_bookmarks: usize,
    shared_review: bool,
    review_identity_set: bool,
    comments_panel_open: bool,
    bookmarks_panel_open: bool,
    scroll_page_before: usize,
    scroll_page_after: usize,
    zoom_min: f64,
    zoom_max: f64,
    find_opened: bool,
    find_query: String,
    find_matches: usize,
    find_keystroke_ms: Vec<f64>,
    scenarios: ScenarioMetrics,
    overall: FrameStats,
    overall_with_find: FrameStats,
}

#[derive(Serialize)]
struct BenchOutput {
    viewport: [u32; 2],
    pixels_per_point: f32,
    scenarios: ScenarioMetrics,
    overall: FrameStats,
    overall_with_find: FrameStats,
    review_pdf: DocBenchReport,
    rm_pdf: Option<DocBenchReport>,
}

struct WarmupStats {
    elapsed_ms: f64,
    frames: usize,
    render_pending: bool,
}

struct DocMeta {
    path: String,
    file_bytes: usize,
    open_ms: f64,
}

struct DocSnapshot {
    pages: usize,
    annotations: usize,
    bookmarks: usize,
    shared_review: bool,
    review_identity_set: bool,
    comments_panel_open: bool,
    bookmarks_panel_open: bool,
}

struct FindOutcome {
    samples: Vec<f64>,
    opened: bool,
    query: String,
    matches: usize,
}

fn usage() -> &'static str {
    "usage: ui_bench (--review-pdf <path> [--rm-pdf <path>] | --cycle-tab <path> ...) [--barriers]"
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = std::env::args().skip(1);
    let mut review_pdf: Option<String> = None;
    let mut rm_pdf: Option<String> = None;
    let mut cycle_tabs: Vec<String> = Vec::new();
    let mut barriers = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--review-pdf" => {
                review_pdf = Some(args.next().ok_or_else(|| format!("missing value for --review-pdf\n{}", usage()))?);
            }
            "--rm-pdf" => {
                rm_pdf = Some(args.next().ok_or_else(|| format!("missing value for --rm-pdf\n{}", usage()))?);
            }
            "--cycle-tab" => {
                cycle_tabs.push(args.next().ok_or_else(|| format!("missing value for --cycle-tab\n{}", usage()))?);
            }
            "--barriers" => barriers = true,
            "-h" | "--help" => {
                eprintln!("{}", usage());
                return Ok(None);
            }
            other => return Err(format!("unknown argument `{other}`\n{}", usage())),
        }
    }

    if review_pdf.is_none() && cycle_tabs.is_empty() {
        return Err(format!("--review-pdf or --cycle-tab is required\n{}", usage()));
    }
    Ok(Some(Args { review_pdf, rm_pdf, cycle_tabs, barriers }))
}

fn barrier(enabled: bool, label: &str) -> Result<(), String> {
    if !enabled {
        return Ok(());
    }
    println!("MARK {label}");
    std::io::stdout().flush().map_err(|e| format!("stdout flush failed at barrier `{label}`: {e}"))?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| format!("stdin read failed at barrier `{label}`: {e}"))?;
    Ok(())
}

fn install_runtime(ctx: &egui::Context) -> Result<(), String> {
    let spec = InstallSpec::new(ShellInfo::default(), Arc::new(NoWindows));
    let res = embed::install(ctx, spec, &ui_fonts(Lang::EN)).map(drop).map_err(|e| format!("failed to install craft runtime: {e}"));
    ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
    res
}

fn configure_app_options(app: &mut PdfCraftApp, ctx: &egui::Context) -> Result<(), String> {
    for (key, value) in [
        ("language", "en"),
        ("update_check_at_start", "false"),
        ("auto-check-shared-review", "false"),
        ("author", REVIEWER_AUTHOR),
        ("email", REVIEWER_EMAIL),
        ("dialog", "none"),
    ] {
        app.set_option(ctx, key, value).map_err(|e| format!("set_option({key}={value}): {e}"))?;
    }
    Ok(())
}

/// Dock Bookmarks open on the left (`Start`) and Comments open on the right (`End`) so both
/// sidebars lay out and render alongside the document on every frame.
fn configure_review_dock(app: &mut PdfCraftApp, ctx: &egui::Context) {
    let bookmarks = Column::new(vec![Group::new(vec![PanelId::Bookmarks], 0)]).with_width(260.0);
    let right_panels = vec![
        PanelId::Comments,
        PanelId::Pages,
        PanelId::Fields,
        PanelId::Layers,
        PanelId::Attachments,
        PanelId::Signatures,
        PanelId::Accessibility,
        PanelId::Tags,
        PanelId::Search,
        PanelId::Compare,
    ];
    let comments = Column::new(vec![Group::new(right_panels, 0)]).with_width(320.0);
    let toolbar = Column::new(vec![Group::new(vec![PanelId::Toolbar], 0)]).with_steps(1);
    let page = Node::split(Axis::X, SplitSize::Ratio(0.74), Node::tabs(vec![PanelId::Document], 0), Node::dock(DockEdge::End, vec![comments]));
    let root = Node::split(Axis::X, SplitSize::Ratio(0.18), Node::dock(DockEdge::Start, vec![bookmarks]), page);
    let toolbar_rect = egui::Rect::from_min_size(egui::pos2(270.0, 14.0), egui::vec2(48.0, 400.0));
    let floating = Floating::new(1, toolbar, toolbar_rect);
    let workspace = Workspace::new(Layout::new(Some(root), vec![floating]));
    if workspace.layout().validate().is_ok() {
        app.dock = Arc::new(workspace);
    } else if let Err(e) = app.set_option(ctx, "panel", "comments") {
        eprintln!("ui_bench: fallback panel comments failed: {e}");
    }
}

fn file_display_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(|| "document.pdf".to_owned(), |n| n.to_string_lossy().into_owned())
}

fn build_harness(pdf_path: &str, bytes: Vec<u8>) -> Result<(Harness<'static, PdfCraftApp>, f64), String> {
    let path_owned = pdf_path.to_owned();
    let name = file_display_name(pdf_path);
    let setup_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let setup_err_cb = Arc::clone(&setup_err);

    let mut harness = Harness::builder()
        .with_size(egui::vec2(VIEWPORT_WIDTH, VIEWPORT_HEIGHT))
        .with_pixels_per_point(PIXELS_PER_POINT)
        .with_step_dt(STEP_DT_SECS)
        .build_eframe(move |cc| {
            let record_err = |err: String| {
                if let Ok(mut slot) = setup_err_cb.lock()
                    && slot.is_none()
                {
                    *slot = Some(err);
                }
            };
            if let Err(e) = install_runtime(&cc.egui_ctx) {
                record_err(e);
            }
            let mut app = PdfCraftApp::new(&cc.egui_ctx);
            if let Err(e) = configure_app_options(&mut app, &cc.egui_ctx) {
                record_err(e);
            }
            app
        });

    if let Ok(mut guard) = setup_err.lock()
        && let Some(err) = guard.take()
    {
        return Err(err);
    }
    // Run one empty frame so Frame 1's `ui_fonts(lang).install(&ctx)` settles before
    // setting `MissingGlyphPolicy::Tofu` and opening the CJK-annotated document.
    harness.ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
    harness.step();
    harness.ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);

    let ctx = harness.ctx.clone();
    let open_start = Instant::now();
    harness.state_mut().open_bytes(&ctx, &name, Some(path_owned), bytes).map_err(|e| format!("open_bytes failed: {e}"))?;
    let open_ms = open_start.elapsed().as_secs_f64() * 1000.0;
    harness.state_mut().set_option(&ctx, "layout", "continuous").map_err(|e| format!("set_option(layout=continuous): {e}"))?;
    configure_review_dock(harness.state_mut(), &ctx);
    Ok((harness, open_ms))
}

fn open_additional_pdf(harness: &mut Harness<'static, PdfCraftApp>, pdf_path: &str) -> Result<(usize, f64), String> {
    let bytes = std::fs::read(pdf_path).map_err(|e| format!("failed to read `{pdf_path}`: {e}"))?;
    let file_bytes = bytes.len();
    let name = file_display_name(pdf_path);
    let ctx = harness.ctx.clone();
    let start = Instant::now();
    harness.state_mut().open_bytes(&ctx, &name, Some(pdf_path.to_owned()), bytes).map_err(|e| format!("open_bytes `{pdf_path}` failed: {e}"))?;
    let open_ms = start.elapsed().as_secs_f64() * 1000.0;
    harness.state_mut().set_option(&ctx, "layout", "continuous").map_err(|e| format!("set_option(layout=continuous): {e}"))?;
    configure_review_dock(harness.state_mut(), &ctx);
    Ok((file_bytes, open_ms))
}

fn run_warmup(harness: &mut Harness<'static, PdfCraftApp>, max_duration: Duration) -> WarmupStats {
    let start = Instant::now();
    let mut frames = 0usize;
    for _ in 0..4 {
        harness.ctx.set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
        harness.step();
        frames += 1;
        if start.elapsed() >= max_duration {
            break;
        }
    }
    // Dismiss any startup recovery dialog from leftover local crash snapshots so it cannot intercept input.
    let ctx = harness.ctx.clone();
    let _ = harness.state_mut().set_option(&ctx, "dialog", "none");
    let mut settled_streak = 0usize;
    while start.elapsed() < max_duration {
        harness.step();
        frames += 1;
        if !harness.state().render_pending() {
            settled_streak += 1;
            if settled_streak >= 3 {
                break;
            }
        } else {
            settled_streak = 0;
            let remaining = max_duration.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(15)));
        }
    }
    WarmupStats { elapsed_ms: start.elapsed().as_secs_f64() * 1000.0, frames, render_pending: harness.state().render_pending() }
}

fn measure_step(harness: &mut Harness<'static, PdfCraftApp>) -> f64 {
    let start = Instant::now();
    harness.step();
    start.elapsed().as_secs_f64() * 1000.0
}

fn active_viewport(harness: &Harness<'static, PdfCraftApp>) -> egui::Rect {
    let fallback = egui::Rect::from_min_max(egui::pos2(260.0, 90.0), egui::pos2(1080.0, 880.0));
    let app = harness.state();
    app.active_ids()
        .and_then(|(index, _)| app.views.get(index))
        .map(|view| view.viewport_rect())
        .filter(|rect| rect.width() > 1.0 && rect.height() > 1.0)
        .unwrap_or(fallback)
}

fn active_page(harness: &Harness<'static, PdfCraftApp>) -> usize {
    let app = harness.state();
    app.active_ids().and_then(|(index, _)| app.views.get(index)).map_or(0, |view| view.current())
}

fn active_zoom(harness: &Harness<'static, PdfCraftApp>) -> f64 {
    let app = harness.state();
    app.active_ids().and_then(|(index, _)| app.views.get(index)).map_or(1.0, |view| view.view.zoom)
}

fn run_idle(harness: &mut Harness<'static, PdfCraftApp>) -> Vec<f64> {
    let mut samples = Vec::with_capacity(IDLE_FRAMES);
    for _ in 0..IDLE_FRAMES {
        samples.push(measure_step(harness));
    }
    samples
}

fn hover_point(vp: egui::Rect, frame: usize) -> egui::Pos2 {
    if frame < HOVER_PAGE_FRAMES {
        let t = (frame as f32) / ((HOVER_PAGE_FRAMES.saturating_sub(1)).max(1) as f32);
        let row = ((frame % 6) as f32) / 5.0;
        let x = vp.left() + vp.width() * (0.15 + 0.70 * t);
        let y = vp.top() + vp.height() * (0.15 + 0.70 * row);
        egui::pos2(x, y)
    } else {
        let sidebar_frames = HOVER_FRAMES.saturating_sub(HOVER_PAGE_FRAMES).saturating_sub(1).max(1);
        let t = ((frame.saturating_sub(HOVER_PAGE_FRAMES)) as f32) / (sidebar_frames as f32);
        let x = (vp.right() + 140.0).min(VIEWPORT_WIDTH - 70.0);
        let y_top = (vp.top() + 80.0).min(VIEWPORT_HEIGHT - 120.0);
        let y_span = (vp.height() - 120.0).clamp(100.0, (VIEWPORT_HEIGHT - y_top - 20.0).max(100.0));
        egui::pos2(x, y_top + y_span * t)
    }
}

fn run_hover_sweep(harness: &mut Harness<'static, PdfCraftApp>) -> Vec<f64> {
    let vp = active_viewport(harness);
    let mut samples = Vec::with_capacity(HOVER_FRAMES);
    for frame in 0..HOVER_FRAMES {
        let pos = hover_point(vp, frame);
        harness.input_mut().events.push(egui::Event::PointerMoved(pos));
        samples.push(measure_step(harness));
    }
    samples
}

fn run_fast_scroll(harness: &mut Harness<'static, PdfCraftApp>) -> (Vec<f64>, usize, usize) {
    let center = active_viewport(harness).center();
    harness.input_mut().events.extend([egui::Event::ModifiersChanged(egui::Modifiers::NONE), egui::Event::PointerMoved(center)]);
    harness.step();

    let page_before = active_page(harness);
    let mut samples = Vec::with_capacity(SCROLL_FRAMES);
    for _ in 0..SCROLL_FRAMES {
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -5.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
            source: egui::MouseWheelSource::Unknown,
        });
        samples.push(measure_step(harness));
    }
    let page_after = active_page(harness);
    (samples, page_before, page_after)
}

fn run_zoom_sweep(harness: &mut Harness<'static, PdfCraftApp>) -> (Vec<f64>, f64, f64) {
    let center = active_viewport(harness).center();
    let zoom_mods = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
    harness.input_mut().events.extend([egui::Event::ModifiersChanged(zoom_mods), egui::Event::PointerMoved(center)]);
    harness.step();

    let initial = active_zoom(harness);
    let mut zoom_min = initial;
    let mut zoom_max = initial;
    let half = ZOOM_FRAMES / 2;
    let mut samples = Vec::with_capacity(ZOOM_FRAMES);

    for frame in 0..ZOOM_FRAMES {
        let dy = if frame < half { 1.0 } else { -1.0 };
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            modifiers: zoom_mods,
            source: egui::MouseWheelSource::Unknown,
        });
        samples.push(measure_step(harness));
        let zoom = active_zoom(harness);
        if zoom.is_finite() {
            zoom_min = zoom_min.min(zoom);
            zoom_max = zoom_max.max(zoom);
        }
    }

    harness.input_mut().events.push(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    harness.step();
    (samples, zoom_min, zoom_max)
}

fn run_find_typing(harness: &mut Harness<'static, PdfCraftApp>) -> FindOutcome {
    let ctx = harness.ctx.clone();
    let opened = harness.state_mut().execute(&ctx, "edit.find");
    for _ in 0..3 {
        harness.step();
    }

    let mut samples = Vec::with_capacity(FIND_QUERY.len());
    for ch in FIND_QUERY.chars() {
        harness.input_mut().events.push(egui::Event::Text(ch.to_string()));
        samples.push(measure_step(harness));
    }

    let app = harness.state();
    let find = app.active_ids().and_then(|(index, _)| app.views.get(index)).and_then(|view| view.find.as_ref());
    let query = find.map_or_else(String::new, |f| f.query.clone());
    let matches = find.map_or(0, |f| f.matches.len());
    FindOutcome { samples, opened, query, matches }
}

fn count_bookmarks(items: &[OutlineItem]) -> usize {
    let mut stack: Vec<&OutlineItem> = items.iter().collect();
    let mut total = 0usize;
    while let Some(item) = stack.pop() {
        total += 1;
        stack.extend(item.children.iter());
    }
    total
}

fn collect_doc_snapshot(app: &PdfCraftApp) -> DocSnapshot {
    let doc = app.active_ids().and_then(|(_, id)| app.session.get(id));
    let layout = app.dock.layout();
    DocSnapshot {
        pages: doc.map_or(0, |d| d.info.pages.len()),
        annotations: doc.map_or(0, |d| d.info.annotations.len()),
        bookmarks: doc.map_or(0, |d| count_bookmarks(&d.info.outline)),
        shared_review: doc.is_some_and(|d| d.shared_review().is_some()),
        review_identity_set: app.comment_prefs.review_identity().is_some(),
        comments_panel_open: layout.panel_state(&PanelId::Comments) == PanelState::Front,
        bookmarks_panel_open: layout.panel_state(&PanelId::Bookmarks) == PanelState::Front,
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let last = sorted.len().saturating_sub(1);
    let pos = (p / 100.0) * (last as f64);
    let lo = (pos.floor() as usize).min(last);
    let hi = (pos.ceil() as usize).min(last);
    let frac = pos - (lo as f64);
    let a = sorted.get(lo).copied().unwrap_or(0.0);
    let b = sorted.get(hi).copied().unwrap_or(a);
    a + (b - a) * frac
}

fn summarize_frames(samples: &[f64]) -> FrameStats {
    if samples.is_empty() {
        return FrameStats { frames: 0, mean_ms: 0.0, p50_ms: 0.0, p95_ms: 0.0, p99_ms: 0.0, max_ms: 0.0, min_ms: 0.0, total_ms: 0.0 };
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let total_ms: f64 = sorted.iter().sum();
    let frames = sorted.len();
    let mean_ms = total_ms / (frames as f64);
    let min_ms = sorted.first().copied().unwrap_or(0.0);
    let max_ms = sorted.last().copied().unwrap_or(0.0);
    FrameStats {
        frames,
        mean_ms: round3(mean_ms),
        p50_ms: round3(percentile_sorted(&sorted, 50.0)),
        p95_ms: round3(percentile_sorted(&sorted, 95.0)),
        p99_ms: round3(percentile_sorted(&sorted, 99.0)),
        max_ms: round3(max_ms),
        min_ms: round3(min_ms),
        total_ms: round3(total_ms),
    }
}

fn mark_label(prefix: &str, name: &str) -> String {
    if prefix.is_empty() { name.to_owned() } else { format!("{prefix}{name}") }
}

fn run_doc_suite(harness: &mut Harness<'static, PdfCraftApp>, meta: DocMeta, barriers: bool, prefix: &str) -> Result<DocBenchReport, String> {
    barrier(barriers, &mark_label(prefix, "after_open"))?;
    let warmup = run_warmup(harness, MAX_WARMUP);
    barrier(barriers, &mark_label(prefix, "after_warmup"))?;

    let snapshot = collect_doc_snapshot(harness.state());

    let idle_samples = run_idle(harness);
    barrier(barriers, &mark_label(prefix, "after_idle"))?;

    let hover_samples = run_hover_sweep(harness);
    barrier(barriers, &mark_label(prefix, "after_hover_sweep"))?;

    let (scroll_samples, scroll_page_before, scroll_page_after) = run_fast_scroll(harness);
    barrier(barriers, &mark_label(prefix, "after_fast_scroll"))?;

    let (zoom_samples, zoom_min, zoom_max) = run_zoom_sweep(harness);
    barrier(barriers, &mark_label(prefix, "after_zoom_sweep"))?;

    let find = run_find_typing(harness);
    barrier(barriers, &mark_label(prefix, "after_find_typing"))?;

    let mut overall_samples = Vec::with_capacity(IDLE_FRAMES + HOVER_FRAMES + SCROLL_FRAMES + ZOOM_FRAMES);
    overall_samples.extend_from_slice(&idle_samples);
    overall_samples.extend_from_slice(&hover_samples);
    overall_samples.extend_from_slice(&scroll_samples);
    overall_samples.extend_from_slice(&zoom_samples);

    let mut all_samples = Vec::with_capacity(overall_samples.len() + find.samples.len());
    all_samples.extend_from_slice(&overall_samples);
    all_samples.extend_from_slice(&find.samples);

    let scenarios = ScenarioMetrics {
        idle: summarize_frames(&idle_samples),
        hover_sweep: summarize_frames(&hover_samples),
        fast_scroll: summarize_frames(&scroll_samples),
        zoom_sweep: summarize_frames(&zoom_samples),
        find_typing: summarize_frames(&find.samples),
    };
    let overall = summarize_frames(&overall_samples);
    let overall_with_find = summarize_frames(&all_samples);
    let find_keystroke_ms = find.samples.iter().copied().map(round3).collect();

    Ok(DocBenchReport {
        path: meta.path,
        file_bytes: meta.file_bytes,
        open_ms: round3(meta.open_ms),
        warmup_ms: round3(warmup.elapsed_ms),
        warmup_frames: warmup.frames,
        render_pending_after_warmup: warmup.render_pending,
        doc_pages: snapshot.pages,
        doc_annotations: snapshot.annotations,
        doc_bookmarks: snapshot.bookmarks,
        shared_review: snapshot.shared_review,
        review_identity_set: snapshot.review_identity_set,
        comments_panel_open: snapshot.comments_panel_open,
        bookmarks_panel_open: snapshot.bookmarks_panel_open,
        scroll_page_before,
        scroll_page_after,
        zoom_min: round3(zoom_min),
        zoom_max: round3(zoom_max),
        find_opened: find.opened,
        find_query: find.query,
        find_matches: find.matches,
        find_keystroke_ms,
        scenarios,
        overall,
        overall_with_find,
    })
}

fn run_short_scroll(harness: &mut Harness<'static, PdfCraftApp>, frames: usize) {
    let center = active_viewport(harness).center();
    harness.input_mut().events.extend([egui::Event::ModifiersChanged(egui::Modifiers::NONE), egui::Event::PointerMoved(center)]);
    harness.step();
    for _ in 0..frames {
        harness.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -4.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
            source: egui::MouseWheelSource::Unknown,
        });
        harness.step();
    }
}

fn settle_and_idle(harness: &mut Harness<'static, PdfCraftApp>, idle_wait: Duration) {
    let _ = run_warmup(harness, MAX_WARMUP);
    std::thread::sleep(idle_wait);
    for _ in 0..2 {
        harness.step();
    }
}

fn run_cycle_tabs(cycle_tabs: Vec<String>, barriers: bool) -> Result<(), String> {
    let idle_wait = Duration::from_millis(600);
    barrier(barriers, "startup")?;
    let first = cycle_tabs.first().ok_or_else(|| "no --cycle-tab paths provided".to_owned())?;
    let first_bytes = std::fs::read(first).map_err(|e| format!("failed to read `{first}`: {e}"))?;
    let (mut harness, _) = build_harness(first, first_bytes)?;
    let _ = run_warmup(&mut harness, MAX_WARMUP);
    run_short_scroll(&mut harness, 15);
    settle_and_idle(&mut harness, idle_wait);
    barrier(barriers, "after_tab_0")?;

    for (idx, path) in cycle_tabs.iter().enumerate().skip(1) {
        let _ = open_additional_pdf(&mut harness, path)?;
        let _ = run_warmup(&mut harness, MAX_WARMUP);
        run_short_scroll(&mut harness, 15);
        settle_and_idle(&mut harness, idle_wait);
        barrier(barriers, &format!("after_tab_{idx}"))?;
    }

    for idx in 0..cycle_tabs.len() {
        harness.state_mut().active = Some(idx);
        for _ in 0..4 {
            harness.step();
        }
    }
    settle_and_idle(&mut harness, idle_wait);
    barrier(barriers, "after_switch_all")?;

    let ctx = harness.ctx.clone();
    while harness.state().views.len() > 1 {
        let last = harness.state().views.len() - 1;
        harness.state_mut().request_close_tab(&ctx, last);
    }
    for _ in 0..8 {
        harness.step();
    }
    settle_and_idle(&mut harness, idle_wait);
    barrier(barriers, "after_close_all_but_one")?;

    if !harness.state().views.is_empty() {
        harness.state_mut().request_close_tab(&ctx, 0);
    }
    for _ in 0..8 {
        harness.step();
    }
    settle_and_idle(&mut harness, idle_wait);
    barrier(barriers, "after_close_all")?;

    let remaining_views = harness.state().views.len();
    let remaining_docs = harness.state().session.docs().len();
    println!("BENCH_JSON:{{\"cycle_tabs\":{},\"remaining_views\":{remaining_views},\"remaining_docs\":{remaining_docs}}}", cycle_tabs.len());
    Ok(())
}

fn main() -> Result<(), String> {
    let Some(args) = parse_args()? else {
        return Ok(());
    };
    if !args.cycle_tabs.is_empty() {
        return run_cycle_tabs(args.cycle_tabs, args.barriers);
    }
    let review_pdf = args.review_pdf.ok_or_else(|| format!("--review-pdf is required\n{}", usage()))?;
    barrier(args.barriers, "startup")?;

    let review_bytes = std::fs::read(&review_pdf).map_err(|e| format!("failed to read `{review_pdf}`: {e}"))?;
    let review_file_bytes = review_bytes.len();
    let (mut harness, review_open_ms) = build_harness(&review_pdf, review_bytes)?;
    let review_meta = DocMeta { path: review_pdf, file_bytes: review_file_bytes, open_ms: review_open_ms };
    let review_report = run_doc_suite(&mut harness, review_meta, args.barriers, "")?;

    let rm_report = match args.rm_pdf {
        Some(rm_path) => {
            let (rm_file_bytes, rm_open_ms) = open_additional_pdf(&mut harness, &rm_path)?;
            let rm_meta = DocMeta { path: rm_path, file_bytes: rm_file_bytes, open_ms: rm_open_ms };
            Some(run_doc_suite(&mut harness, rm_meta, args.barriers, "rm_")?)
        }
        None => None,
    };

    barrier(args.barriers, "before_exit")?;

    let output = BenchOutput {
        viewport: [VIEWPORT_WIDTH as u32, VIEWPORT_HEIGHT as u32],
        pixels_per_point: PIXELS_PER_POINT,
        scenarios: review_report.scenarios.clone(),
        overall: review_report.overall.clone(),
        overall_with_find: review_report.overall_with_find.clone(),
        review_pdf: review_report,
        rm_pdf: rm_report,
    };
    let json = serde_json::to_string(&output).map_err(|e| format!("JSON serialization failed: {e}"))?;
    println!("BENCH_JSON:{json}");
    Ok(())
}
