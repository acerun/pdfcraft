//! Phase 0 benchmark & fixture seeder for the Read + Comment Review performance overhaul.
//!
//! Two CLI modes:
//! 1. Seed mode:
//!    `review_bench --seed-400 <shell_pdf> <review_dir_400> <out_embedded_pdf>`
//! 2. Benchmark mode:
//!    `review_bench --rm-pdf <path> --review-pdf <path> --review-dir-600 <dir> --scan-pdf <path> [--barriers]`
//!
//! Build with `--release`; emits a single final `BENCH_JSON:{...}` line in benchmark mode.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use pdfcraft_engine::shared_review::{ReviewFileInput, ReviewMode, ReviewerIdentity, SharedReviewMetadata};
use pdfcraft_engine::{DocId, Edit, Markup, NewAnnotation, NoteIcon, OpenMode, Session, Shape, Style};
use pdfcraft_render::{
    OutlineItem, PageInfo, PageRenderer, PageText, ParsedPdfHandle, RenderCancel, RenderConfig, RenderPriority, RenderRequest, RenderRuntime,
    RenderedPage, RequestKind, Tile, device_pixels,
};

type BenchResult<T> = Result<T, Box<dyn Error>>;

const MY_AUTHOR: &str = "Me Reviewer";
const MY_EMAIL: &str = "me.reviewer@example.com";
const MY_XML_FILENAME: &str = "me.reviewer.at.example.com.xml";

const VIEWPORT_WIDTH_PX: f32 = 1440.0;
const THUMB_WIDTH_PX: f32 = 240.0;
const DEEP_ZOOM_PT: f32 = 96.0 / 72.0;
const DEEP_ZOOM_FACTOR: f32 = 4.0;
const DEEP_ZOOM_TILE_PX: u32 = 1024;
const DEEP_ZOOM_STEPS: u32 = 10;
const THUMB_BATCH_COUNT: usize = 20;
const CRUD_REPS: usize = 5;
const SAVE_CYCLES: usize = 5;
const TEXT_SAMPLE_PAGES: usize = 50;
const SEARCH_REPS: usize = 5;
const SEARCH_NEEDLE: &str = "register";

const RM_COLD_PAGES: [usize; 5] = [0, 10, 100, 1000, 2500];
const SCAN_COLD_PAGES: [usize; 5] = [0, 5, 25, 30, 35];
const RM_PAN_PAGE: usize = 10;
const SCAN_PAN_PAGE: usize = 0;

const USAGE: &str = "\
usage:
  review_bench --seed-400 <shell_pdf> <review_dir_400> <out_embedded_pdf>
  review_bench --rm-pdf <path> --review-pdf <path> --review-dir-600 <dir> --scan-pdf <path> [--barriers]";

enum CliMode {
    Seed(SeedConfig),
    Bench(BenchConfig),
}

struct SeedConfig {
    shell_pdf: PathBuf,
    review_dir: PathBuf,
    out_pdf: PathBuf,
}

struct BenchConfig {
    rm_pdf: PathBuf,
    review_pdf: PathBuf,
    review_dir_600: PathBuf,
    scan_pdf: PathBuf,
    barriers: bool,
}

struct OpenMetrics {
    read_ms: f64,
    open_to_metadata_ms: f64,
    first_pixel_ms: f64,
    stage2_scan_ms: f64,
    pages: usize,
    annotations: usize,
    links: usize,
    outline_items: usize,
    file_size_bytes: usize,
}

struct RenderMetrics {
    page_render_cold_ms: f64,
    page_render_cold_samples_ms: Vec<f64>,
    page_render_warm_ms: f64,
    page_render_warm_samples_ms: Vec<f64>,
    thumb_batch_20_ms: f64,
    thumb_batch_20_reused_ms: f64,
    deep_zoom_pan_4x_10steps_ms: f64,
    deep_zoom_pan_4x_10steps_reused_ms: f64,
}

struct CommentCrudMetrics {
    reps: usize,
    add_highlight_ms: f64,
    add_note_ms: f64,
    reply_ms: f64,
    edit_contents_ms: f64,
    delete_ms: f64,
    undo_ms: f64,
    redo_ms: f64,
    shared_review_pending_ms: f64,
    shared_review_pending_60x_ms: f64,
    shared_review_pending_total: usize,
}

struct Save5xMetrics {
    save_ms: Vec<f64>,
    median_ms: f64,
    max_ms: f64,
    file_growth_kb: f64,
    save_bytes_median_ms: f64,
    check_save_median_ms: f64,
    write_file_median_ms: f64,
    mark_saved_median_ms: f64,
    initial_bytes: usize,
    final_bytes: usize,
}

struct SharedReviewPullMetrics {
    read_xmls_ms: f64,
    pull_ms: f64,
    added: usize,
    updated: usize,
    removed: usize,
    unchanged: usize,
    total_server_items: usize,
    reviewers: usize,
}

struct SharedReviewPublishMetrics {
    publish_plan_ms: f64,
    added: usize,
    updated: usize,
    deleted: usize,
    unchanged: usize,
    xml_bytes: usize,
}

struct TextSearchMetrics {
    sampled_pages: usize,
    total_pages: usize,
    extract_50p_ms: f64,
    extract_50p_reused_ms: f64,
    extract_full_est_ms: f64,
    extract_full_reused_est_ms: f64,
    find_keystroke_50p_ms: f64,
    find_keystroke_full_est_ms: f64,
    matches_50p: usize,
    glyphs_50p: usize,
}

struct BenchReport {
    open_rm: OpenMetrics,
    open_review_400: OpenMetrics,
    open_scan: OpenMetrics,
    render_rm: RenderMetrics,
    render_scan: RenderMetrics,
    comment_crud: CommentCrudMetrics,
    save_5x: Save5xMetrics,
    shared_review_pull_200: SharedReviewPullMetrics,
    shared_review_publish: SharedReviewPublishMetrics,
    text_search: TextSearchMetrics,
}

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(prefix: &str) -> Self {
        let name = format!("{prefix}_{}.pdf", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn main() -> BenchResult<()> {
    match parse_args()? {
        CliMode::Seed(cfg) => run_seed_mode(&cfg),
        CliMode::Bench(cfg) => run_bench_mode(&cfg),
    }
}

fn parse_args() -> BenchResult<CliMode> {
    let mut args = std::env::args().skip(1);
    let Some(first) = args.next() else {
        return Err(USAGE.into());
    };
    if first == "--seed-400" {
        let shell_pdf = PathBuf::from(args.next().ok_or(USAGE)?);
        let review_dir = PathBuf::from(args.next().ok_or(USAGE)?);
        let out_pdf = PathBuf::from(args.next().ok_or(USAGE)?);
        if let Some(extra) = args.next() {
            return Err(format!("unexpected argument: {extra}\n{USAGE}").into());
        }
        return Ok(CliMode::Seed(SeedConfig { shell_pdf, review_dir, out_pdf }));
    }
    parse_bench_args(first, args)
}

fn parse_bench_args(first: String, mut rest: impl Iterator<Item = String>) -> BenchResult<CliMode> {
    let mut rm_pdf = None;
    let mut review_pdf = None;
    let mut review_dir_600 = None;
    let mut scan_pdf = None;
    let mut barriers = false;

    let mut current = Some(first);
    while let Some(flag) = current {
        match flag.as_str() {
            "--rm-pdf" => rm_pdf = Some(PathBuf::from(rest.next().ok_or("missing value for --rm-pdf")?)),
            "--review-pdf" => review_pdf = Some(PathBuf::from(rest.next().ok_or("missing value for --review-pdf")?)),
            "--review-dir-600" => review_dir_600 = Some(PathBuf::from(rest.next().ok_or("missing value for --review-dir-600")?)),
            "--scan-pdf" => scan_pdf = Some(PathBuf::from(rest.next().ok_or("missing value for --scan-pdf")?)),
            "--barriers" => barriers = true,
            other => return Err(format!("unknown argument: {other}\n{USAGE}").into()),
        }
        current = rest.next();
    }

    Ok(CliMode::Bench(BenchConfig {
        rm_pdf: rm_pdf.ok_or("missing required flag --rm-pdf")?,
        review_pdf: review_pdf.ok_or("missing required flag --review-pdf")?,
        review_dir_600: review_dir_600.ok_or("missing required flag --review-dir-600")?,
        scan_pdf: scan_pdf.ok_or("missing required flag --scan-pdf")?,
        barriers,
    }))
}

fn run_seed_mode(cfg: &SeedConfig) -> BenchResult<()> {
    let raw = fs::read(&cfg.shell_pdf)?;
    let name = file_name_string(&cfg.shell_pdf);
    let path_str = cfg.shell_pdf.to_string_lossy().into_owned();
    let mut session = Session::new();
    let id = session.open(name, Some(path_str), Arc::new(raw), None)?;

    let files = read_review_dir(&cfg.review_dir, MY_XML_FILENAME)?;
    let report = session.sync_shared_review_pull(id, &files)?;
    let saved = session.save_bytes(id)?;

    if let Some(parent) = cfg.out_pdf.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&cfg.out_pdf, saved.as_slice())?;

    let annot_count = session.get(id).map_or(0, |d| d.info.annotations.len());
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "seeded {}: added={} updated={} removed={} total_server_items={} annotations={} bytes={}",
        cfg.out_pdf.display(),
        report.added,
        report.updated,
        report.removed,
        report.total_server_items,
        annot_count,
        saved.len()
    )?;
    out.flush()?;
    Ok(())
}

fn run_bench_mode(cfg: &BenchConfig) -> BenchResult<()> {
    barrier(cfg.barriers, "baseline")?;

    let mut session = Session::new();

    // ── RM PDF: M1 open + M2 render + M7 text search ────────────────────────────────────────
    let (rm_id, rm_bytes, open_rm) = bench_open(&mut session, &cfg.rm_pdf)?;
    barrier(cfg.barriers, "after_open_rm")?;

    let render_rm = bench_render(&session, rm_id, &RM_COLD_PAGES, RM_PAN_PAGE)?;
    barrier(cfg.barriers, "after_render_rm")?;

    let text_search = bench_text_search(&session, rm_id)?;
    barrier(cfg.barriers, "after_text_search_rm")?;
    session.close(rm_id);
    drop(rm_bytes);

    // ── Scan/CAD PDF: M1 open + M2 render ───────────────────────────────────────────────────
    let (scan_id, scan_bytes, open_scan) = bench_open(&mut session, &cfg.scan_pdf)?;
    barrier(cfg.barriers, "after_open_scan")?;

    let render_scan = bench_render(&session, scan_id, &SCAN_COLD_PAGES, SCAN_PAN_PAGE)?;
    barrier(cfg.barriers, "after_render_scan")?;
    session.close(scan_id);
    drop(scan_bytes);

    // ── Review-400 PDF: M1 open + M4 comment CRUD ───────────────────────────────────────────
    let (review_id, review_bytes, open_review_400) = bench_open(&mut session, &cfg.review_pdf)?;
    barrier(cfg.barriers, "after_open_review_400")?;

    let comment_crud = bench_comment_crud(&mut session, review_id)?;
    barrier(cfg.barriers, "after_comment_crud")?;
    session.close(review_id);

    // ── Review-400 PDF: M5 5x save cycles on pristine document ──────────────────────────────
    let save_doc_id = reopen_bytes(&mut session, &cfg.review_pdf, &review_bytes)?;
    let save_5x = bench_save_5x(&mut session, save_doc_id, review_bytes.len(), cfg.barriers)?;
    session.close(save_doc_id);

    // ── Review-400 PDF: M6 shared-review pull (+200) & publish plan on pristine document ────
    let pull_doc_id = reopen_bytes(&mut session, &cfg.review_pdf, &review_bytes)?;
    let (shared_review_pull_200, shared_review_publish) = bench_shared_review(&mut session, pull_doc_id, &cfg.review_dir_600)?;
    barrier(cfg.barriers, "after_shared_review")?;
    session.close(pull_doc_id);
    drop(review_bytes);

    let report = BenchReport {
        open_rm,
        open_review_400,
        open_scan,
        render_rm,
        render_scan,
        comment_crud,
        save_5x,
        shared_review_pull_200,
        shared_review_publish,
        text_search,
    };

    let json = format_bench_json(&report);
    let mut out = io::stdout().lock();
    writeln!(out, "BENCH_JSON:{json}")?;
    out.flush()?;
    Ok(())
}

// ── M1: Open & first pixel ──────────────────────────────────────────────────────────────────

fn bench_open(session: &mut Session, path: &Path) -> BenchResult<(DocId, Arc<Vec<u8>>, OpenMetrics)> {
    let t_read = Instant::now();
    let raw = fs::read(path)?;
    let read_ms = elapsed_ms(t_read);
    let file_size_bytes = raw.len();
    let bytes = Arc::new(raw);

    let name = file_name_string(path);
    let path_str = path.to_string_lossy().into_owned();
    let t_open = Instant::now();
    let prepared = session.open_context().with_mode(OpenMode::Progressive).prepare_open(name, Some(path_str), bytes.clone(), None)?;
    let id = session.commit_open(prepared);
    let open_to_metadata_ms = elapsed_ms(t_open);

    let (page0, parsed, config) = {
        let doc = session.get(id).ok_or("opened document missing from session")?;
        let page0 = doc.info.pages.first().cloned().ok_or("document has no pages")?;
        (page0, doc.parsed(), session.render_config(id).unwrap_or_default().on_screen())
    };
    let scale = page_scale_for_width(&page0, VIEWPORT_WIDTH_PX);
    let runtime = session.render_runtime();

    let t_px = Instant::now();
    let req = RenderRequest { page: 0, kind: RequestKind::Pixels, tile: None, scale, tag: 0, preview: false, ..Default::default() };
    let out = runtime.render_blocking(&parsed, config, req, RenderPriority::Visible, RenderCancel::none());
    check_rendered_pixel(out)?;
    let first_pixel_ms = elapsed_ms(t_px);

    let stage2_scan_ms = if let Some(input) = session.prepare_background_scan(id) {
        let t_s2 = Instant::now();
        let res = pdfcraft_engine::execute_background_scan(input);
        let _ = session.commit_background_scan(res);
        elapsed_ms(t_s2)
    } else {
        0.0
    };

    let doc = session.get(id).ok_or("opened document missing after stage 2")?;
    let pages = doc.info.pages.len();
    let annotations = doc.info.annotations.len();
    let links = doc.info.links.len();
    let outline_items = count_outline_items(&doc.info.outline);

    let metrics =
        OpenMetrics { read_ms, open_to_metadata_ms, first_pixel_ms, stage2_scan_ms, pages, annotations, links, outline_items, file_size_bytes };
    Ok((id, bytes, metrics))
}

fn reopen_bytes(session: &mut Session, path: &Path, bytes: &Arc<Vec<u8>>) -> BenchResult<DocId> {
    let name = file_name_string(path);
    let path_str = path.to_string_lossy().into_owned();
    Ok(session.open(name, Some(path_str), bytes.clone(), None)?)
}

// ── M2: Render (cold, warm 1.5x, 20 thumbnails, 4x deep-zoom pan) ──────────────────────────

fn bench_render(session: &Session, id: DocId, cold_candidates: &[usize], pan_page_target: usize) -> BenchResult<RenderMetrics> {
    let doc = session.get(id).ok_or("missing document for render benchmark")?;
    let pages_info = &doc.info.pages;
    if pages_info.is_empty() {
        return Err("document has no pages".into());
    }
    let parsed = doc.parsed();
    let runtime = session.render_runtime();
    let config = session.render_config(id).unwrap_or_default().on_screen();
    let cold_pages = clamp_pages(cold_candidates, pages_info.len());

    let (cold_samples, warm_samples) = bench_cold_and_warm(&runtime, &parsed, &config, pages_info, &cold_pages)?;
    let (thumb_batch_20_ms, thumb_batch_20_reused_ms) = bench_thumb_batch(&runtime, &parsed, &config, pages_info)?;
    let (deep_zoom_pan_4x_10steps_ms, deep_zoom_pan_4x_10steps_reused_ms) =
        bench_deep_zoom_pan(&runtime, &parsed, &config, pages_info, pan_page_target)?;

    Ok(RenderMetrics {
        page_render_cold_ms: median(&cold_samples),
        page_render_cold_samples_ms: cold_samples,
        page_render_warm_ms: median(&warm_samples),
        page_render_warm_samples_ms: warm_samples,
        thumb_batch_20_ms,
        thumb_batch_20_reused_ms,
        deep_zoom_pan_4x_10steps_ms,
        deep_zoom_pan_4x_10steps_reused_ms,
    })
}

fn bench_cold_and_warm(
    runtime: &RenderRuntime,
    parsed: &ParsedPdfHandle,
    config: &RenderConfig,
    pages_info: &[PageInfo],
    cold_pages: &[usize],
) -> BenchResult<(Vec<f64>, Vec<f64>)> {
    let mut cold_samples = Vec::with_capacity(cold_pages.len());
    let mut warm_samples = Vec::with_capacity(cold_pages.len());
    let cancel = RenderCancel::none();

    for &page in cold_pages {
        let info = pages_info.get(page).ok_or("cold page index out of bounds")?;
        let base_scale = page_scale_for_width(info, VIEWPORT_WIDTH_PX);

        let t_cold = Instant::now();
        let req_cold = RenderRequest { page, kind: RequestKind::Pixels, tile: None, scale: base_scale, tag: 0, preview: false, ..Default::default() };
        check_rendered_pixel(runtime.render_blocking(parsed, config.clone(), req_cold, RenderPriority::Visible, cancel.clone()))?;
        cold_samples.push(elapsed_ms(t_cold));

        let t_warm = Instant::now();
        let req_warm =
            RenderRequest { page, kind: RequestKind::Pixels, tile: None, scale: base_scale * 1.5, tag: 1, preview: false, ..Default::default() };
        check_rendered_pixel(runtime.render_blocking(parsed, config.clone(), req_warm, RenderPriority::Visible, cancel.clone()))?;
        warm_samples.push(elapsed_ms(t_warm));
    }

    Ok((cold_samples, warm_samples))
}

fn bench_thumb_batch(runtime: &RenderRuntime, parsed: &ParsedPdfHandle, config: &RenderConfig, pages_info: &[PageInfo]) -> BenchResult<(f64, f64)> {
    let total_pages = pages_info.len();
    let cancel = RenderCancel::none();

    let t_docpages = Instant::now();
    for i in 0..THUMB_BATCH_COUNT {
        let page = i % total_pages;
        let info = pages_info.get(page).ok_or("thumb page out of bounds")?;
        let scale = page_scale_for_width(info, THUMB_WIDTH_PX);
        let req = RenderRequest { page, kind: RequestKind::Pixels, tile: None, scale, tag: 0, preview: true, ..Default::default() };
        check_rendered_pixel(runtime.render_blocking(parsed, config.clone(), req, RenderPriority::Thumbnail, cancel.clone()))?;
    }
    let thumb_batch_20_ms = elapsed_ms(t_docpages);

    let ready = parsed.get_or_open(&cancel).map_err(|e| format!("parse failed: {e:?}"))?;
    let t_reused = Instant::now();
    let mut renderer = PageRenderer::from_parsed(ready, config.clone());
    renderer
        .with_session(|session| -> BenchResult<()> {
            for i in 0..THUMB_BATCH_COUNT {
                let page = i % total_pages;
                let info = pages_info.get(page).ok_or("thumb page out of bounds")?;
                let scale = page_scale_for_width(info, THUMB_WIDTH_PX);
                let req = RenderRequest { page, kind: RequestKind::Pixels, tile: None, scale, tag: 0, preview: true, ..Default::default() };
                check_rendered_pixel(session.render(req, None))?;
            }
            Ok(())
        })
        .map_err(|e| -> Box<dyn Error> { e.into() })??;
    let thumb_batch_20_reused_ms = elapsed_ms(t_reused);

    Ok((thumb_batch_20_ms, thumb_batch_20_reused_ms))
}

fn bench_deep_zoom_pan(
    runtime: &RenderRuntime,
    parsed: &ParsedPdfHandle,
    config: &RenderConfig,
    pages_info: &[PageInfo],
    pan_page_target: usize,
) -> BenchResult<(f64, f64)> {
    let page = if pan_page_target < pages_info.len() { pan_page_target } else { 0 };
    let info = pages_info.get(page).ok_or("pan page index out of bounds")?;
    let scale = DEEP_ZOOM_FACTOR * DEEP_ZOOM_PT;
    let tiles = pan_tiles(info, scale);
    let cancel = RenderCancel::none();

    let t_docpages = Instant::now();
    for &tile in &tiles {
        let req = RenderRequest { page, kind: RequestKind::Pixels, tile: Some(tile), scale, tag: 0, preview: false, ..Default::default() };
        check_rendered_pixel(runtime.render_blocking(parsed, config.clone(), req, RenderPriority::Tile, cancel.clone()))?;
    }
    let pan_docpages_ms = elapsed_ms(t_docpages);

    let ready = parsed.get_or_open(&cancel).map_err(|e| format!("parse failed: {e:?}"))?;
    let t_reused = Instant::now();
    let mut renderer = PageRenderer::from_parsed(ready, config.clone());
    renderer
        .with_session(|session| -> BenchResult<()> {
            for &tile in &tiles {
                let req = RenderRequest { page, kind: RequestKind::Pixels, tile: Some(tile), scale, tag: 0, preview: false, ..Default::default() };
                check_rendered_pixel(session.render(req, None))?;
            }
            Ok(())
        })
        .map_err(|e| -> Box<dyn Error> { e.into() })??;
    let pan_reused_ms = elapsed_ms(t_reused);

    Ok((pan_docpages_ms, pan_reused_ms))
}

fn pan_tiles(info: &PageInfo, scale: f32) -> Vec<Tile> {
    let full_w = device_pixels(info.width, scale);
    let full_h = device_pixels(info.height, scale);
    let tw = DEEP_ZOOM_TILE_PX.min(full_w.max(1));
    let th = DEEP_ZOOM_TILE_PX.min(full_h.max(1));
    let max_x = full_w.saturating_sub(tw);
    let max_y = full_h.saturating_sub(th);
    let denom = u64::from(DEEP_ZOOM_STEPS.saturating_sub(1).max(1));

    (0..DEEP_ZOOM_STEPS)
        .map(|step| {
            let x = u32::try_from(u64::from(max_x) * u64::from(step) / denom).unwrap_or(max_x);
            let y = u32::try_from(u64::from(max_y) * u64::from(step) / denom).unwrap_or(max_y);
            Tile { x, y, w: tw, h: th }
        })
        .collect()
}

// ── M4: Comment CRUD & shared_review_pending ────────────────────────────────────────────────

#[derive(Default)]
struct CrudSamples {
    add_hl: Vec<f64>,
    add_note: Vec<f64>,
    reply: Vec<f64>,
    edit_contents: Vec<f64>,
    delete: Vec<f64>,
    undo: Vec<f64>,
    redo: Vec<f64>,
}

fn bench_comment_crud(session: &mut Session, id: DocId) -> BenchResult<CommentCrudMetrics> {
    let identity = ReviewerIdentity::new(MY_AUTHOR, MY_EMAIL);
    let author = identity.review_author();
    let page_count = session.get(id).ok_or("missing review document")?.info.pages.len();
    if page_count == 0 {
        return Err("review document has no pages".into());
    }

    let mut samples = CrudSamples::default();
    for rep in 0..CRUD_REPS {
        let page = rep % page_count;
        run_crud_rep(session, id, page, rep, &author, &mut samples)?;
    }

    let doc = session.get(id).ok_or("missing review document after CRUD")?;
    let t_one = Instant::now();
    let pending_one = doc.shared_review_pending(&identity);
    let shared_review_pending_ms = elapsed_ms(t_one);

    let t_60 = Instant::now();
    let mut checksum = 0usize;
    for _ in 0..60 {
        checksum = checksum.wrapping_add(doc.shared_review_pending(&identity).total());
    }
    black_box((pending_one, checksum));
    let shared_review_pending_60x_ms = elapsed_ms(t_60);

    Ok(CommentCrudMetrics {
        reps: CRUD_REPS,
        add_highlight_ms: median(&samples.add_hl),
        add_note_ms: median(&samples.add_note),
        reply_ms: median(&samples.reply),
        edit_contents_ms: median(&samples.edit_contents),
        delete_ms: median(&samples.delete),
        undo_ms: median(&samples.undo),
        redo_ms: median(&samples.redo),
        shared_review_pending_ms,
        shared_review_pending_60x_ms,
        shared_review_pending_total: pending_one.total(),
    })
}

fn run_crud_rep(session: &mut Session, id: DocId, page: usize, rep: usize, author: &str, samples: &mut CrudSamples) -> BenchResult<()> {
    let info = session.get(id).and_then(|d| d.info.pages.get(page)).cloned().ok_or("CRUD page out of bounds")?;
    let (quad, note_pt) = anchor_box_for_rep(&info, rep);

    let hl_shape = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![quad] };
    let hl = NewAnnotation {
        page,
        style: Style::default_for(&hl_shape),
        shape: hl_shape,
        contents: format!("Bench highlight rep {rep}"),
        author: author.to_owned(),
    };
    let t0 = Instant::now();
    session.apply(id, Edit::AddAnnotation(hl))?;
    samples.add_hl.push(elapsed_ms(t0));

    let note_tag = format!("Bench note rep {rep}");
    let note_shape = Shape::Note { at: note_pt, icon: NoteIcon::Comment };
    let note =
        NewAnnotation { page, style: Style::default_for(&note_shape), shape: note_shape, contents: note_tag.clone(), author: author.to_owned() };
    let t0 = Instant::now();
    session.apply(id, Edit::AddAnnotation(note))?;
    samples.add_note.push(elapsed_ms(t0));

    let note_idx = find_annotation_index(session, id, page, &note_tag)?;
    let t0 = Instant::now();
    session.apply(id, Edit::ReplyToAnnotation { page, index: note_idx, text: format!("Bench reply rep {rep}"), author: author.to_owned() })?;
    samples.reply.push(elapsed_ms(t0));

    let note_idx = find_annotation_index(session, id, page, &note_tag)?;
    let t0 = Instant::now();
    session.apply(id, Edit::SetAnnotationContents { page, index: note_idx, text: format!("Bench note rep {rep} edited") })?;
    samples.edit_contents.push(elapsed_ms(t0));

    let t0 = Instant::now();
    session.apply(id, Edit::DeleteAnnotation { page, index: note_idx })?;
    samples.delete.push(elapsed_ms(t0));

    let t0 = Instant::now();
    let _ = session.undo(id)?;
    samples.undo.push(elapsed_ms(t0));

    let t0 = Instant::now();
    let _ = session.redo(id)?;
    samples.redo.push(elapsed_ms(t0));
    Ok(())
}

// ── M5: 5x incremental save cycles ──────────────────────────────────────────────────────────

struct SaveRun<'a> {
    author: &'a str,
    temp_path: &'a Path,
    total: Vec<f64>,
    save_bytes: Vec<f64>,
    check_save: Vec<f64>,
    write_file: Vec<f64>,
    mark_saved: Vec<f64>,
}

impl<'a> SaveRun<'a> {
    fn new(author: &'a str, temp_path: &'a Path) -> Self {
        Self {
            author,
            temp_path,
            total: Vec::with_capacity(SAVE_CYCLES),
            save_bytes: Vec::with_capacity(SAVE_CYCLES),
            check_save: Vec::with_capacity(SAVE_CYCLES),
            write_file: Vec::with_capacity(SAVE_CYCLES),
            mark_saved: Vec::with_capacity(SAVE_CYCLES),
        }
    }
}

fn bench_save_5x(session: &mut Session, id: DocId, initial_bytes: usize, barriers: bool) -> BenchResult<Save5xMetrics> {
    let author = ReviewerIdentity::new("Bench Save", "bench.save@example.com").review_author();
    let page_count = session.get(id).ok_or("missing review document for save_5x")?.info.pages.len();
    if page_count == 0 {
        return Err("review document has no pages".into());
    }

    let temp_guard = TempFileGuard::new("pdfcraft_review_bench_save");
    let mut run = SaveRun::new(&author, temp_guard.path());
    let mut final_bytes = initial_bytes;

    for cycle in 0..SAVE_CYCLES {
        let page = cycle % page_count;
        final_bytes = run_save_cycle(session, id, page, cycle, &mut run)?;
    }

    barrier(barriers, "after_save_5")?;

    let file_growth_kb = (final_bytes as f64 - initial_bytes as f64) / 1024.0;
    Ok(Save5xMetrics {
        median_ms: median(&run.total),
        max_ms: max_val(&run.total),
        save_ms: run.total,
        file_growth_kb,
        save_bytes_median_ms: median(&run.save_bytes),
        check_save_median_ms: median(&run.check_save),
        write_file_median_ms: median(&run.write_file),
        mark_saved_median_ms: median(&run.mark_saved),
        initial_bytes,
        final_bytes,
    })
}

fn run_save_cycle(session: &mut Session, id: DocId, page: usize, cycle: usize, run: &mut SaveRun<'_>) -> BenchResult<usize> {
    let info = session.get(id).and_then(|d| d.info.pages.get(page)).cloned().ok_or("save_5x page out of bounds")?;
    let (_, note_pt) = anchor_box_for_rep(&info, cycle);
    let note_shape = Shape::Note { at: note_pt, icon: NoteIcon::Note };
    let note = NewAnnotation {
        page,
        style: Style::default_for(&note_shape),
        shape: note_shape,
        contents: format!("Bench save cycle {cycle}"),
        author: run.author.to_owned(),
    };
    session.apply(id, Edit::AddAnnotation(note))?;

    let temp_path_str = run.temp_path.to_string_lossy().into_owned();
    let t_total = Instant::now();

    let t_sb = Instant::now();
    let bytes = session.save_bytes(id)?;
    run.save_bytes.push(elapsed_ms(t_sb));

    let t_cs = Instant::now();
    session.check_save(id, &bytes)?;
    run.check_save.push(elapsed_ms(t_cs));

    let t_wr = Instant::now();
    fs::write(run.temp_path, bytes.as_slice())?;
    run.write_file.push(elapsed_ms(t_wr));

    let t_ms = Instant::now();
    session.mark_saved(id, bytes.clone(), Some(temp_path_str))?;
    run.mark_saved.push(elapsed_ms(t_ms));

    run.total.push(elapsed_ms(t_total));
    Ok(bytes.len())
}

// ── M6: Shared Review Pull (+200) & Publish Plan ────────────────────────────────────────────

fn bench_shared_review(
    session: &mut Session,
    id: DocId,
    review_dir_600: &Path,
) -> BenchResult<(SharedReviewPullMetrics, SharedReviewPublishMetrics)> {
    let identity = ReviewerIdentity::new(MY_AUTHOR, MY_EMAIL);
    let my_xml_name = identity.xml_filename()?;

    let t_read = Instant::now();
    let files = read_review_dir(review_dir_600, &my_xml_name)?;
    let read_xmls_ms = elapsed_ms(t_read);

    let t_pull = Instant::now();
    let report = session.sync_shared_review_pull(id, &files)?;
    let pull_ms = elapsed_ms(t_pull);

    add_two_local_review_comments(session, id, &identity)?;

    let mut existing_my_xml: Option<&str> = None;
    let mut other_xmls: Vec<(String, String)> = Vec::new();
    for file in &files {
        if file.is_mine {
            existing_my_xml = Some(file.xml.as_str());
        } else {
            other_xmls.push((file.filename.clone(), file.xml.clone()));
        }
    }

    let has_meta = session.get(id).and_then(|d| d.shared_review()).is_some();
    let fallback_meta = SharedReviewMetadata {
        mode: ReviewMode::SharedFolder,
        review_id: String::new(),
        initiator: String::new(),
        source_uri: String::new(),
        driver: String::new(),
        version_info: "26".to_owned(),
        server_dir: review_dir_600.to_string_lossy().into_owned(),
    };

    let t_pub = Instant::now();
    let plan = if has_meta {
        session.plan_shared_review_publish(id, &identity, existing_my_xml, &other_xmls, false)?
    } else {
        session.plan_shared_review_publish_with(id, &fallback_meta, &identity, existing_my_xml, &other_xmls, false)?
    };
    let publish_plan_ms = elapsed_ms(t_pub);

    let pull_metrics = SharedReviewPullMetrics {
        read_xmls_ms,
        pull_ms,
        added: report.added,
        updated: report.updated,
        removed: report.removed,
        unchanged: report.unchanged,
        total_server_items: report.total_server_items,
        reviewers: report.reviewers,
    };
    let publish_metrics = SharedReviewPublishMetrics {
        publish_plan_ms,
        added: plan.added.len(),
        updated: plan.updated.len(),
        deleted: plan.deleted.len(),
        unchanged: plan.unchanged,
        xml_bytes: plan.xml.as_ref().map_or(0, String::len),
    };
    Ok((pull_metrics, publish_metrics))
}

fn add_two_local_review_comments(session: &mut Session, id: DocId, identity: &ReviewerIdentity) -> BenchResult<()> {
    let page_count = session.get(id).ok_or("missing review document")?.info.pages.len();
    if page_count == 0 {
        return Err("review document has no pages".into());
    }
    let author = identity.review_author();

    let page0 = session.get(id).and_then(|d| d.info.pages.first()).cloned().ok_or("missing page 0")?;
    let (_, note_pt) = anchor_box_for_rep(&page0, 0);
    let note_shape = Shape::Note { at: note_pt, icon: NoteIcon::Comment };
    session.apply(
        id,
        Edit::AddAnnotation(NewAnnotation {
            page: 0,
            style: Style::default_for(&note_shape),
            shape: note_shape,
            contents: "Bench publish local comment 1".to_owned(),
            author: author.clone(),
        }),
    )?;

    let page_b = 1 % page_count;
    let info_b = session.get(id).and_then(|d| d.info.pages.get(page_b)).cloned().ok_or("missing second page")?;
    let (quad, _) = anchor_box_for_rep(&info_b, 1);
    let hl_shape = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![quad] };
    session.apply(
        id,
        Edit::AddAnnotation(NewAnnotation {
            page: page_b,
            style: Style::default_for(&hl_shape),
            shape: hl_shape,
            contents: "Bench publish local comment 2".to_owned(),
            author,
        }),
    )?;

    Ok(())
}

// ── M7: Text extraction & search (50 sampled pages + full-doc extrapolation) ────────────────

fn bench_text_search(session: &Session, id: DocId) -> BenchResult<TextSearchMetrics> {
    let doc = session.get(id).ok_or("missing document for text search benchmark")?;
    let total_pages = doc.info.pages.len();
    if total_pages == 0 {
        return Err("document has no pages".into());
    }
    let parsed = doc.parsed();
    let runtime = session.render_runtime();
    let config = session.render_config(id).unwrap_or_default();
    let pages = sampled_pages(total_pages, TEXT_SAMPLE_PAGES);
    let cancel = RenderCancel::none();

    let t_per_page = Instant::now();
    let mut glyph_checksum = 0usize;
    for &page in &pages {
        let req = RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() };
        let out = runtime.render_blocking(&parsed, config.clone(), req, RenderPriority::Text, cancel.clone());
        if let Some(text) = out.text {
            glyph_checksum = glyph_checksum.wrapping_add(text.glyphs.len());
        }
    }
    black_box(glyph_checksum);
    let extract_50p_ms = elapsed_ms(t_per_page);

    let ready = parsed.get_or_open(&cancel).map_err(|e| format!("parse failed: {e:?}"))?;
    let t_reused = Instant::now();
    let mut renderer = PageRenderer::from_parsed(ready, config);
    let mut texts: Vec<Arc<PageText>> = Vec::with_capacity(pages.len());
    renderer
        .with_session(|session| {
            for &page in &pages {
                let req = RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() };
                let out = session.render(req, None);
                if let Some(text) = out.text {
                    texts.push(text);
                }
            }
        })
        .map_err(|e| -> Box<dyn Error> { e.into() })?;
    let extract_50p_reused_ms = elapsed_ms(t_reused);

    let mut find_samples = Vec::with_capacity(SEARCH_REPS);
    let mut matches_50p = 0usize;
    for _ in 0..SEARCH_REPS {
        let t_find = Instant::now();
        let mut hits = 0usize;
        for text in &texts {
            hits += text.find_opts(SEARCH_NEEDLE, false, false).len();
        }
        black_box(hits);
        find_samples.push(elapsed_ms(t_find));
        matches_50p = hits;
    }

    let find_keystroke_50p_ms = median(&find_samples);
    let glyphs_50p: usize = texts.iter().map(|t| t.glyphs.len()).sum();
    let scale = total_pages as f64 / pages.len().max(1) as f64;

    Ok(TextSearchMetrics {
        sampled_pages: pages.len(),
        total_pages,
        extract_50p_ms,
        extract_50p_reused_ms,
        extract_full_est_ms: extract_50p_ms * scale,
        extract_full_reused_est_ms: extract_50p_reused_ms * scale,
        find_keystroke_50p_ms,
        find_keystroke_full_est_ms: find_keystroke_50p_ms * scale,
        matches_50p,
        glyphs_50p,
    })
}

// ── Shared helpers ──────────────────────────────────────────────────────────────────────────

fn barrier(enabled: bool, label: &str) -> BenchResult<()> {
    if !enabled {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    writeln!(out, "MARK {label}")?;
    out.flush()?;
    drop(out);

    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line)?;
    Ok(())
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        let lo = sorted.get(mid.saturating_sub(1)).copied().unwrap_or(0.0);
        let hi = sorted.get(mid).copied().unwrap_or(0.0);
        (lo + hi) * 0.5
    } else {
        sorted.get(mid).copied().unwrap_or(0.0)
    }
}

fn max_val(values: &[f64]) -> f64 {
    values.iter().copied().fold(0.0_f64, f64::max)
}

fn file_name_string(path: &Path) -> String {
    path.file_name().map_or_else(|| "bench.pdf".to_owned(), |n| n.to_string_lossy().into_owned())
}

fn page_scale_for_width(page: &PageInfo, target_width_px: f32) -> f32 {
    let width = if page.width.is_finite() && page.width > 1.0 { page.width } else { 612.0 };
    (target_width_px / width).clamp(0.01, 40.0)
}

fn check_rendered_pixel(out: RenderedPage) -> BenchResult<()> {
    let req_page = out.request.page;
    if let Some(err) = out.error {
        return Err(format!("render failed on page {}: {err}", req_page + 1).into());
    }
    if out.width == 0 || out.height == 0 {
        return Err(format!("empty raster on page {}", req_page + 1).into());
    }
    black_box((out.width, out.height, out.rgba.len()));
    Ok(())
}

fn count_outline_items(items: &[OutlineItem]) -> usize {
    let mut stack: Vec<&OutlineItem> = items.iter().collect();
    let mut total = 0usize;
    while let Some(item) = stack.pop() {
        total += 1;
        stack.extend(item.children.iter());
    }
    total
}

fn clamp_pages(candidates: &[usize], total_pages: usize) -> Vec<usize> {
    if total_pages == 0 {
        return Vec::new();
    }
    candidates.iter().map(|&p| if p < total_pages { p } else { p % total_pages }).collect()
}

fn sampled_pages(total_pages: usize, target: usize) -> Vec<usize> {
    let n = target.min(total_pages);
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0];
    }
    (0..n).map(|i| (i * (total_pages - 1)) / (n - 1)).collect()
}

fn anchor_box_for_rep(page: &PageInfo, rep: usize) -> ([f64; 8], [f64; 2]) {
    let [cx0, cy0, cx1, cy1] = page.crop.map(f64::from);
    let (min_x, max_x) = (cx0.min(cx1), cx0.max(cx1));
    let (min_y, max_y) = (cy0.min(cy1), cy0.max(cy1));
    let w = (max_x - min_x).max(100.0);
    let h = (max_y - min_y).max(100.0);

    let x0 = min_x + w * 0.15;
    let x1 = min_x + w * 0.45;
    let frac = (0.70 - 0.06 * (rep as f64)).clamp(0.15, 0.85);
    let y0 = min_y + h * frac;
    let y1 = y0 + 12.0;

    let quad = [x0, y1, x1, y1, x0, y0, x1, y0];
    let note_at = [x0, (y0 - 24.0).max(min_y + 12.0)];
    (quad, note_at)
}

fn find_annotation_index(session: &Session, id: DocId, page: usize, contents: &str) -> BenchResult<usize> {
    let doc = session.get(id).ok_or("missing document in session")?;
    doc.info
        .annotations
        .iter()
        .rev()
        .find(|a| a.page == page && a.contents.as_deref() == Some(contents))
        .map(|a| a.index)
        .ok_or_else(|| format!("could not locate annotation {contents:?} on page {page}").into())
}

fn read_review_dir(dir: &Path, my_filename: &str) -> BenchResult<Vec<ReviewFileInput>> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".xml") {
            continue;
        }
        entries.push((name, path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut files = Vec::with_capacity(entries.len());
    for (filename, path) in entries {
        let raw_xml = fs::read_to_string(&path)?;
        let xml = match raw_xml.strip_prefix('\u{feff}') {
            Some(stripped) => stripped.to_owned(),
            None => raw_xml,
        };
        let is_mine = filename.eq_ignore_ascii_case(my_filename);
        files.push(ReviewFileInput { filename, xml, is_mine });
    }
    Ok(files)
}

// ── Minimal valid JSON formatter (no external serde_json dependency in pdfcraft-engine) ─────

fn fmt_f64(v: f64) -> String {
    if v.is_finite() { format!("{v:.3}") } else { "0.000".to_owned() }
}

fn fmt_f64_array(values: &[f64]) -> String {
    let mut out = String::from("[");
    for (i, &v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&fmt_f64(v));
    }
    out.push(']');
    out
}

fn format_bench_json(r: &BenchReport) -> String {
    let mut out = String::with_capacity(2048);
    out.push('{');
    out.push_str("\"open_rm\":");
    write_open_json(&mut out, &r.open_rm);
    out.push_str(",\"open_review_400\":");
    write_open_json(&mut out, &r.open_review_400);
    out.push_str(",\"open_scan\":");
    write_open_json(&mut out, &r.open_scan);
    out.push_str(",\"render_rm\":");
    write_render_json(&mut out, &r.render_rm);
    out.push_str(",\"render_scan\":");
    write_render_json(&mut out, &r.render_scan);
    out.push_str(",\"comment_crud\":");
    write_crud_json(&mut out, &r.comment_crud);
    out.push_str(",\"save_5x\":");
    write_save_json(&mut out, &r.save_5x);
    out.push_str(",\"shared_review_pull_200\":");
    write_pull_json(&mut out, &r.shared_review_pull_200);
    out.push_str(",\"shared_review_publish\":");
    write_publish_json(&mut out, &r.shared_review_publish);
    out.push_str(",\"text_search\":");
    write_text_search_json(&mut out, &r.text_search);
    out.push('}');
    out
}

fn write_open_json(out: &mut String, m: &OpenMetrics) {
    let _ = write!(
        out,
        "{{\"read_ms\":{},\"open_to_metadata_ms\":{},\"first_pixel_ms\":{},\"stage2_scan_ms\":{},\"pages\":{},\"annotations\":{},\"links\":{},\"outline_items\":{},\"file_size_bytes\":{}}}",
        fmt_f64(m.read_ms),
        fmt_f64(m.open_to_metadata_ms),
        fmt_f64(m.first_pixel_ms),
        fmt_f64(m.stage2_scan_ms),
        m.pages,
        m.annotations,
        m.links,
        m.outline_items,
        m.file_size_bytes
    );
}

fn write_render_json(out: &mut String, m: &RenderMetrics) {
    let _ = write!(
        out,
        "{{\"page_render_cold_ms\":{},\"page_render_cold_samples_ms\":{},\"page_render_warm_ms\":{},\"page_render_warm_samples_ms\":{},\"thumb_batch_20_ms\":{},\"thumb_batch_20_reused_ms\":{},\"deep_zoom_pan_4x_10steps_ms\":{},\"deep_zoom_pan_4x_10steps_reused_ms\":{}}}",
        fmt_f64(m.page_render_cold_ms),
        fmt_f64_array(&m.page_render_cold_samples_ms),
        fmt_f64(m.page_render_warm_ms),
        fmt_f64_array(&m.page_render_warm_samples_ms),
        fmt_f64(m.thumb_batch_20_ms),
        fmt_f64(m.thumb_batch_20_reused_ms),
        fmt_f64(m.deep_zoom_pan_4x_10steps_ms),
        fmt_f64(m.deep_zoom_pan_4x_10steps_reused_ms)
    );
}

fn write_crud_json(out: &mut String, m: &CommentCrudMetrics) {
    let _ = write!(
        out,
        "{{\"reps\":{},\"add_highlight_ms\":{},\"add_note_ms\":{},\"reply_ms\":{},\"edit_contents_ms\":{},\"delete_ms\":{},\"undo_ms\":{},\"redo_ms\":{},\"shared_review_pending_ms\":{},\"shared_review_pending_60x_ms\":{},\"shared_review_pending_total\":{}}}",
        m.reps,
        fmt_f64(m.add_highlight_ms),
        fmt_f64(m.add_note_ms),
        fmt_f64(m.reply_ms),
        fmt_f64(m.edit_contents_ms),
        fmt_f64(m.delete_ms),
        fmt_f64(m.undo_ms),
        fmt_f64(m.redo_ms),
        fmt_f64(m.shared_review_pending_ms),
        fmt_f64(m.shared_review_pending_60x_ms),
        m.shared_review_pending_total
    );
}

fn write_save_json(out: &mut String, m: &Save5xMetrics) {
    let _ = write!(
        out,
        "{{\"save_ms\":{},\"median_ms\":{},\"max_ms\":{},\"file_growth_kb\":{},\"save_bytes_median_ms\":{},\"check_save_median_ms\":{},\"write_file_median_ms\":{},\"mark_saved_median_ms\":{},\"initial_bytes\":{},\"final_bytes\":{}}}",
        fmt_f64_array(&m.save_ms),
        fmt_f64(m.median_ms),
        fmt_f64(m.max_ms),
        fmt_f64(m.file_growth_kb),
        fmt_f64(m.save_bytes_median_ms),
        fmt_f64(m.check_save_median_ms),
        fmt_f64(m.write_file_median_ms),
        fmt_f64(m.mark_saved_median_ms),
        m.initial_bytes,
        m.final_bytes
    );
}

fn write_pull_json(out: &mut String, m: &SharedReviewPullMetrics) {
    let _ = write!(
        out,
        "{{\"read_xmls_ms\":{},\"pull_ms\":{},\"added\":{},\"updated\":{},\"removed\":{},\"unchanged\":{},\"total_server_items\":{},\"reviewers\":{}}}",
        fmt_f64(m.read_xmls_ms),
        fmt_f64(m.pull_ms),
        m.added,
        m.updated,
        m.removed,
        m.unchanged,
        m.total_server_items,
        m.reviewers
    );
}

fn write_publish_json(out: &mut String, m: &SharedReviewPublishMetrics) {
    let _ = write!(
        out,
        "{{\"publish_plan_ms\":{},\"added\":{},\"updated\":{},\"deleted\":{},\"unchanged\":{},\"xml_bytes\":{}}}",
        fmt_f64(m.publish_plan_ms),
        m.added,
        m.updated,
        m.deleted,
        m.unchanged,
        m.xml_bytes
    );
}

fn write_text_search_json(out: &mut String, m: &TextSearchMetrics) {
    let _ = write!(
        out,
        "{{\"sampled_pages\":{},\"total_pages\":{},\"extract_50p_ms\":{},\"extract_50p_reused_ms\":{},\"extract_full_est_ms\":{},\"extract_full_reused_est_ms\":{},\"find_keystroke_50p_ms\":{},\"find_keystroke_full_est_ms\":{},\"matches_50p\":{},\"glyphs_50p\":{}}}",
        m.sampled_pages,
        m.total_pages,
        fmt_f64(m.extract_50p_ms),
        fmt_f64(m.extract_50p_reused_ms),
        fmt_f64(m.extract_full_est_ms),
        fmt_f64(m.extract_full_reused_est_ms),
        fmt_f64(m.find_keystroke_50p_ms),
        fmt_f64(m.find_keystroke_full_est_ms),
        m.matches_50p,
        m.glyphs_50p
    );
}
