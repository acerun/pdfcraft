//! Integration tests for Shared Review UI preferences, notice bar, background check/publish,
//! and cross-user reply deletion protection.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use craft::host::ManualJobs;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use pdfcraft_cos::{Dict, Object, PdfString, SaveOptions, write_full};
use pdfcraft_engine::{Edit, Markup, NewAnnotation, Shape, Style};
use pdfcraft_ui_egui::{PdfCraftApp, ReviewBusy, settings};

use crate::control::{app_with_manual_jobs, new_app};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pdfcraft-ui-shared-review-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp review dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    if raw.starts_with('/') { format!("file://{raw}") } else { format!("file:///{raw}") }
}

fn plain_pdf() -> Vec<u8> {
    let mut cos = pdfcraft_cos::Document::new_empty();
    let root = cos.root().unwrap();
    let pages = cos.get(root).as_dict().unwrap().reference(b"Pages").unwrap();
    let mut page = Dict::new();
    page.set(b"Type".to_vec(), Object::name("Page"));
    page.set(b"Parent".to_vec(), Object::Ref(pages));
    page.set(b"MediaBox".to_vec(), Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]));
    let page_ref = cos.add(page);
    cos.update_dict(pages, |d| {
        d.set(b"Count".to_vec(), Object::Int(1));
        d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(page_ref)]));
    })
    .unwrap();
    write_full(&cos, &SaveOptions::default()).unwrap()
}

fn shared_review_pdf(source_uri: &str) -> Vec<u8> {
    let mut cos = pdfcraft_cos::Document::open(std::sync::Arc::new(plain_pdf())).unwrap();
    let root = cos.root().unwrap();
    let js = format!(
        r#"Collab.registerReview({{
            id: (new String("rev-ui-test-1")),
            initiator: (new String("lead@example.com")),
            source: (new String("{source_uri}")),
            driver: (new String("urn://ns.adobe.com/Collaboration/SharedReview/SMB")),
            versionInfo: (new Number(26))
        }});"#
    );
    let mut action = Dict::new();
    action.set(b"S".to_vec(), Object::name("JavaScript"));
    action.set(b"JS".to_vec(), PdfString::text(&js));
    let action_ref = cos.add(action);

    let mut js_tree = Dict::new();
    js_tree.set(b"Names".to_vec(), Object::Array(vec![Object::String(PdfString::text("Collab")), Object::Ref(action_ref)]));
    let js_tree_ref = cos.add(js_tree);

    let mut names = Dict::new();
    names.set(b"JavaScript".to_vec(), Object::Ref(js_tree_ref));
    let names_ref = cos.add(names);
    cos.update_dict(root, |d| d.set(b"Names".to_vec(), Object::Ref(names_ref))).unwrap();

    write_full(&cos, &SaveOptions::default()).unwrap()
}

fn finish_jobs(h: &mut Harness<'static, PdfCraftApp>, jobs: &ManualJobs) {
    jobs.run_all();
    h.run_steps(4);
}

#[test]
fn shared_review_email_and_auto_check_round_trip_through_settings() {
    let mut app = new_app();
    app.comment_prefs.author = "Alice".into();
    app.comment_prefs.email = "alice@example.com".into();
    app.comment_prefs.auto_check_shared_review = false;

    let snapshot = app.settings_snapshot();
    let mut restored = new_app();
    assert!(restored.comment_prefs.auto_check_shared_review, "default auto-check is enabled");
    restored.apply_settings(&snapshot);
    assert_eq!(restored.comment_prefs.email, "alice@example.com");
    assert!(!restored.comment_prefs.auto_check_shared_review);

    let identity = restored.comment_prefs.review_identity().expect("valid email produces identity");
    assert_eq!(identity.author, "Alice");
    assert_eq!(identity.xml_filename().unwrap(), "alice.at.example.com.xml");

    // Oversized and padded values are trimmed and clamped on import.
    let huge = format!(r#"{{"email": "  {}@example.com  ", "auto_check_shared_review": true}}"#, "a".repeat(500));
    restored.apply_settings(&settings::import_json(&huge).0);
    assert!(restored.comment_prefs.email.chars().count() < 500);
    assert!(!restored.comment_prefs.email.is_empty());
    assert!(!restored.comment_prefs.email.starts_with(' '));
    assert!(restored.comment_prefs.auto_check_shared_review);
}

#[test]
fn shared_review_bar_appears_only_for_shared_review_documents() {
    let dir = TempDir::new("bar");
    let uri = path_to_file_uri(dir.path());
    let review_bytes = shared_review_pdf(&uri);

    let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.comment_prefs.auto_check_shared_review = false;
        app.open_bytes(&cc.egui_ctx, "plain.pdf", None, plain_pdf()).unwrap();
        app
    });
    h.run_steps(3);
    assert!(h.query_by_label("Check for new comments").is_none(), "plain PDF must not show Shared Review bar");

    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "spec_review.pdf", None, review_bytes).unwrap();
    h.run_steps(3);
    assert!(h.query_by_label("Check for new comments").is_some(), "shared-review PDF shows Check button");
    assert!(h.query_by_label("Publish comments").is_some(), "shared-review PDF shows Publish button");
    assert!(h.query_by_label("Set email…").is_some(), "bar offers Set email when email is unset");
}

fn alice_initial_xml() -> &'static str {
    r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:00:00 +08:00</lastBuildDate>
<item><title>Highlight Annotation by Alice (alice@example.com)</title>
<guid>0-alice-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Check timing&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:highlight color="#ffd100" coords="50,710,150,710,50,700,150,700" creationdate="D:20261218100000+08'00'" date="D:20261218100000+08'00'" flags="print" intent="Highlight" name="alice-1" opacity="0.4" page="0" rect="50,700,150,710" reftype="R" subject="Highlight" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,596,816,710"/></m:highlight>
</item></channel></rss>"##
}

fn alice_reply_xml(target_uuid: &str) -> String {
    format!(
        r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:05:00 +08:00</lastBuildDate>
<item><title>Reply by Alice (alice@example.com)</title>
<guid>0-alice-reply-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Please keep this&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:05:00 +08:00</pubDate>
<m:text color="#ffd100" creationdate="D:20261218100500+08'00'" date="D:20261218100500+08'00'" flags="print" inreplyto="{target_uuid}" name="alice-reply-1" page="0" rect="50,600,70,620" replyType="R" subject="Sticky Note" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item></channel></rss>"##
    )
}

fn build_sync_harness(review_uri: String) -> (Harness<'static, PdfCraftApp>, std::sync::Arc<ManualJobs>) {
    let (mut app, jobs) = app_with_manual_jobs();
    let review_bytes = shared_review_pdf(&review_uri);
    let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.set_option(&cc.egui_ctx, "author", "Bob").unwrap();
        app.set_option(&cc.egui_ctx, "email", "bob@example.com").unwrap();
        app.set_option(&cc.egui_ctx, "auto-check-shared-review", "false").unwrap();
        app.open_bytes(&cc.egui_ctx, "spec_review.pdf", None, review_bytes).unwrap();
        app
    });
    h.run_steps(3);
    (h, jobs)
}

#[test]
fn manual_jobs_check_publish_and_cross_user_reply_protection() {
    let dir = TempDir::new("sync");
    std::fs::write(dir.path().join("alice.at.example.com.xml"), alice_initial_xml()).unwrap();
    let (mut h, jobs) = build_sync_harness(path_to_file_uri(dir.path()));

    // 1. Check pulls Alice's comment without dirtying the clean shell PDF.
    h.get_by_label("Check for new comments").click();
    h.run_steps(2);
    assert_eq!(h.state().views[0].shared_review.busy, Some(ReviewBusy::Checking));
    finish_jobs(&mut h, &jobs);
    assert_eq!(h.state().views[0].shared_review.busy, None);

    let id = h.state().views[0].id;
    let doc = h.state().session.get(id).unwrap();
    assert!(!doc.dirty, "pulling colleagues' comments must not mark the PDF dirty");
    assert_eq!(doc.info.annotations.len(), 1);
    assert_eq!(doc.info.annotations[0].name.as_deref(), Some("alice-1"));

    // 2. Bob adds a highlight using the shared-review author format and publishes it.
    let author = h.state().comment_prefs.author_for(Some(doc));
    assert_eq!(author, "Bob (bob@example.com)");
    let hl = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[50.0, 610.0, 120.0, 610.0, 50.0, 600.0, 120.0, 600.0]] };
    let ctx = h.ctx.clone();
    assert!(h.state_mut().apply_edit(
        &ctx,
        Edit::AddAnnotation(NewAnnotation { page: 0, style: Style::default_for(&hl), shape: hl, contents: "Bob note".into(), author })
    ));
    h.run_steps(2);

    h.get_by_label("Publish comments").click();
    h.run_steps(2);
    assert_eq!(h.state().views[0].shared_review.busy, Some(ReviewBusy::Publishing));
    finish_jobs(&mut h, &jobs);
    assert_eq!(h.state().views[0].shared_review.busy, None);

    let bob_file = dir.path().join("bob.at.example.com.xml");
    assert!(bob_file.is_file(), "publish writes bob.at.example.com.xml");
    let bob_xml = std::fs::read_to_string(&bob_file).unwrap();
    assert!(bob_xml.contains("Bob note"));
    assert!(!bob_xml.contains("Check timing"), "Alice's comment must never appear in Bob's XML");
    let bob_uuid =
        h.state().session.get(id).unwrap().shared_review_sync().remote_mine.iter().next().cloned().expect("published highlight UUID is tracked");

    // 3. Alice replies to Bob's comment on the server; Bob deletes his comment locally.
    std::fs::write(dir.path().join("alice.at.example.com.xml"), alice_reply_xml(&bob_uuid)).unwrap();
    let bob_index = h
        .state()
        .session
        .get(id)
        .unwrap()
        .info
        .annotations
        .iter()
        .find(|a| a.contents.as_deref() == Some("Bob note"))
        .expect("Bob highlight exists")
        .index;
    assert!(h.state_mut().apply_edit(&ctx, Edit::DeleteAnnotation { page: 0, index: bob_index }));
    h.run_steps(2);

    // Without force_delete, Bob's comment is kept on server and the bar offers "Publish anyway".
    h.get_by_label("Publish comments").click();
    h.run_steps(2);
    finish_jobs(&mut h, &jobs);
    assert_eq!(h.state().views[0].shared_review.blocked_deletes, 1);
    assert!(std::fs::read_to_string(&bob_file).unwrap().contains("Bob note"));
    assert!(h.query_by_label("Publish anyway").is_some(), "bar offers Publish anyway when a delete is blocked");

    // Clicking "Publish anyway" forces deletion and clears blocked_deletes.
    h.get_by_label("Publish anyway").click();
    h.run_steps(2);
    finish_jobs(&mut h, &jobs);
    assert_eq!(h.state().views[0].shared_review.blocked_deletes, 0);
    assert!(!std::fs::read_to_string(&bob_file).unwrap().contains("Bob note"));
}

#[test]
fn desktop_review_layout_hides_welcome_docks_bookmarks_left_and_filters_comments() {
    let dir = TempDir::new("desktop_review");
    let uri = path_to_file_uri(dir.path());
    let mut cos = pdfcraft_cos::Document::open(std::sync::Arc::new(shared_review_pdf(&uri))).unwrap();
    let root = cos.root().unwrap();
    // Add a nested outline so Expand/Collapse all bookmark buttons appear.
    let child_ref = cos.add(pdfcraft_cos::Dict::new());
    let parent_ref = cos.add(pdfcraft_cos::Dict::new());
    let outlines_ref = cos.add(pdfcraft_cos::Dict::new());
    cos.update_dict(child_ref, |d| {
        d.set(b"Title".to_vec(), pdfcraft_cos::PdfString::text("Section 1.1"));
        d.set(b"Parent".to_vec(), pdfcraft_cos::Object::Ref(parent_ref));
    })
    .unwrap();
    cos.update_dict(parent_ref, |d| {
        d.set(b"Title".to_vec(), pdfcraft_cos::PdfString::text("Chapter 1"));
        d.set(b"Parent".to_vec(), pdfcraft_cos::Object::Ref(outlines_ref));
        d.set(b"First".to_vec(), pdfcraft_cos::Object::Ref(child_ref));
        d.set(b"Last".to_vec(), pdfcraft_cos::Object::Ref(child_ref));
        d.set(b"Count".to_vec(), pdfcraft_cos::Object::Int(-1));
    })
    .unwrap();
    cos.update_dict(outlines_ref, |d| {
        d.set(b"Type".to_vec(), pdfcraft_cos::Object::name("Outlines"));
        d.set(b"First".to_vec(), pdfcraft_cos::Object::Ref(parent_ref));
        d.set(b"Last".to_vec(), pdfcraft_cos::Object::Ref(parent_ref));
        d.set(b"Count".to_vec(), pdfcraft_cos::Object::Int(1));
    })
    .unwrap();
    cos.update_dict(root, |d| d.set(b"Outlines".to_vec(), pdfcraft_cos::Object::Ref(outlines_ref))).unwrap();
    let bytes = pdfcraft_cos::write_full(&cos, &pdfcraft_cos::SaveOptions::default()).unwrap();

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.comment_prefs.auto_check_shared_review = false;
        app.updates_enabled = false;
        app.show_brand_welcome = false;
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);

    // Home hides Discord, Welcome header, and community card.
    assert!(h.query_by_label("Discord").is_none());
    assert!(h.query_by_label_contains("Welcome to PdfCraft").is_none());
    assert!(h.query_by_label("Join the ArtCraft community").is_none());

    // Open shared-review PDF with nested bookmarks -> Bookmarks on left, Comments on right.
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "manual_review.pdf", None, bytes).unwrap();
    h.run_steps(5);

    // Chapter 1 starts collapsed (/Count -1); clicking Expand all reveals Section 1.1.
    let expand_btn = h.get_by_label("Expand all bookmarks");
    assert!(expand_btn.rect().center().x < 450.0, "Bookmarks panel sits on the left");
    assert!(h.query_by_label_contains("Section 1.1").is_none());
    expand_btn.click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Section 1.1").is_some(), "Expand all opens nested bookmarks");
    h.get_by_label("Collapse all bookmarks").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Section 1.1").is_none(), "Collapse all folds nested bookmarks");

    // Shared Review sync card sits inside the right-hand Comments panel, not over the left canvas.
    let check_btn = h.get_by_label("Check for new comments");
    assert!(check_btn.rect().center().x > 900.0, "Shared Review card is inside the right-hand Comments panel");
    // Comments header also exposes compact Sync & Publish quick shortcuts, with generous space
    // between More options and Close Comments so Close is never misclicked.
    assert!(h.get_by_label("Sync comments").rect().center().x > 900.0);
    assert!(h.get_by_label("Publish").rect().center().x > 900.0);
    let more_comments = h.get_by_label("More options").rect();
    let close_comments = h.get_by_label("Close Comments").rect();
    assert!(
        more_comments.right() + 12.0 <= close_comments.left(),
        "More options ({more_comments:?}) keeps generous separation from Close Comments ({close_comments:?})"
    );
    // Bookmarks header keeps Panel menu vertically aligned with and well separated from Close Bookmarks.
    let bm_menu = h.get_by_label(craft::ui::docking::DockWords::default().panel_menu.as_str()).rect();
    let bm_close = h.get_by_label("Close Bookmarks").rect();
    assert!(bm_menu.right() + 12.0 <= bm_close.left(), "Bookmarks panel menu ({bm_menu:?}) keeps clear separation from Close ({bm_close:?})");
    assert!((bm_menu.center().y - bm_close.center().y).abs() < 4.0, "Bookmarks panel menu and Close share the same vertical centerline");
    // Column bars above Bookmarks and Comments are hidden (no empty gray strip at top of columns).
    assert!(h.get_by_label("Expand all bookmarks").rect().top() < 120.0, "Bookmarks header sits near the top without an empty column bar");

    // Add two comments (one Accepted, one None) and verify the chip-based filter popover.
    let hl1 = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[40.0, 650.0, 120.0, 650.0, 40.0, 640.0, 120.0, 640.0]] };
    assert!(h.state_mut().apply_edit(
        &ctx,
        Edit::AddAnnotation(NewAnnotation {
            page: 0,
            style: Style::default_for(&hl1),
            shape: hl1,
            contents: "Unreviewed highlight".into(),
            author: "Alice".into(),
        })
    ));
    let hl2 = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[40.0, 620.0, 120.0, 620.0, 40.0, 610.0, 120.0, 610.0]] };
    assert!(h.state_mut().apply_edit(
        &ctx,
        Edit::AddAnnotation(NewAnnotation {
            page: 0,
            style: Style::default_for(&hl2),
            shape: hl2,
            contents: "Accepted highlight".into(),
            author: "Bob".into(),
        })
    ));
    assert!(
        h.state_mut()
            .apply_edit(&ctx, Edit::SetAnnotationStatus { page: 0, index: 1, state: pdfcraft_engine::ReviewState::Accepted, author: "Bob".into() })
    );
    h.run_steps(4);

    h.get_by_label("Filter comments").click();
    h.run_steps(3);
    h.get_by_label("Accepted").click();
    h.run_steps(2);
    h.get_by_label("Apply").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("Accepted highlight").is_some(), "Accepted comment stays visible");
    assert!(h.query_by_label_contains("Unreviewed highlight").is_none(), "None-status comment is filtered out");
}

#[test]
fn search_next_preserves_horizontal_centering_when_match_is_visible() {
    // Build a 2-page PDF with matches on the left and right sides of the text column.
    let page1 = "BT /F1 12 Tf 100 700 Td (target left) Tj ET BT /F1 12 Tf 430 400 Td (target right) Tj ET";
    let page2 = "BT /F1 12 Tf 110 650 Td (target page2) Tj ET";
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 7 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{page1}\nendstream", page1.len()),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 6 0 R /Resources << /Font << /F1 7 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{page2}\nendstream", page2.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objs.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "search_center.pdf", None, pdf).unwrap();
    h.run_steps(4);

    // Zoom in slightly wider than the viewport (~135%) and centre horizontally so the whole text
    // column (x=100..500) is visible while page margins extend past the viewport edges.
    {
        let v = &mut h.state_mut().views[0];
        v.view.fit = pdfcraft_ui_egui::canvas::Fit::None;
        v.view.zoom = 1.35;
    }
    h.run_steps(4);
    let vp = h.state().views[0].viewport_rect();
    let page_rect = h.state().views[0].page_screen_rect(0).expect("page 0 placed");
    assert!(page_rect.width() > vp.width(), "page is wider than viewport so horizontal scrolling is active");
    let shift = page_rect.center().x - vp.center().x;
    h.state_mut().views[0].view.offset.0 += f64::from(shift);
    h.run_steps(4);
    let centered_offset_x = h.state().views[0].view.offset.0;

    // Search for "target" and wait until all 3 matches across both pages are found.
    h.state_mut().views[0].open_find();
    h.state_mut().views[0].find.as_mut().unwrap().query = "target".into();
    h.state_mut().views[0].rerun_find();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline && h.state().views[0].find.as_ref().unwrap().matches.len() < 3 {
        h.run_steps(2);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(h.state().views[0].find.as_ref().unwrap().matches.len(), 3);
    h.run_steps(4);

    // Stepping Next across left -> right -> page 2 keeps horizontal scroll centred without jitter.
    for step in 0..3 {
        h.state_mut().views[0].find_step(true);
        h.run_steps(4);
        let after_x = h.state().views[0].view.offset.0;
        assert!((after_x - centered_offset_x).abs() < 2.0, "step {step}: horizontal offset shifted from {centered_offset_x} to {after_x}");
    }
}

fn build_pdf(objs: &[String]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objs.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    pdf
}

#[test]
fn watermark_toggle_defaults_hidden_and_refreshes_text_layer() {
    let page = concat!(
        "0 g BT /F1 12 Tf 72 700 Td (Clean body text) Tj ET\n",
        "0.8 g BT /F1 42 Tf 0.707 0.707 -0.707 0.707 120 200 Tm (Yuntu Microelectronics) Tj ET\n",
    );
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{page}endstream", page.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ]);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.hide_watermarks_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "wm.pdf", None, pdf).unwrap();
    h.run_steps(4);

    let doc_id = h.state().views[0].id;
    assert!(h.state().session.get(doc_id).unwrap().watermarks_hidden(), "watermarks hidden by default in review build");

    // Verify Show watermarks toggle button sits right next to Bookmarks in the top mode bar.
    let bm_rect = h.get_by_role_and_label(egui::accesskit::Role::Button, "Bookmarks").rect();
    let wm_rect = h.get_by_label("Show watermarks").rect();
    assert!((wm_rect.center().y - bm_rect.center().y).abs() < 4.0, "watermark button aligns with Bookmarks button");
    assert!(wm_rect.left() >= bm_rect.right() - 1.0 && wm_rect.left() - bm_rect.right() < 24.0, "watermark button sits beside Bookmarks");

    let wait_text = |h: &mut Harness<PdfCraftApp>| -> String {
        h.state_mut().views[0].view.continuous = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            h.run_steps(2);
            if h.state_mut().views[0].select_all()
                && let Some(text) = h.state().views[0].selected_text()
            {
                return text;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for extracted page text");
    };

    let initial = wait_text(&mut h);
    assert!(initial.contains("Clean body text"), "body text extracted: {initial}");
    assert!(!initial.contains("Yuntu"), "watermark omitted from text layer by default: {initial}");

    // Verify the floating review Toolbar directly exposes Underline, Strikethrough, Replace, and Insert text.
    for (label, expected) in [
        ("Underline text", pdfcraft_ui_egui::comments::CommentTool::Underline),
        ("Strikethrough text", pdfcraft_ui_egui::comments::CommentTool::StrikeOut),
        ("Replace text", pdfcraft_ui_egui::comments::CommentTool::ReplaceText),
        ("Insert text", pdfcraft_ui_egui::comments::CommentTool::Caret),
        ("Add a text box", pdfcraft_ui_egui::comments::CommentTool::TextBox),
    ] {
        h.get_by_label(label).click();
        h.run_steps(2);
        assert_eq!(h.state().quick_tool, pdfcraft_ui_egui::QuickTool::Comment(expected), "toolbar button {label} activates {expected:?}");
    }
    h.get_by_label("Select").click();
    h.run_steps(2);

    // Toggle watermarks ON via the toolbar button.
    h.get_by_label("Show watermarks").click();
    h.run_steps(4);
    assert!(!h.state().session.get(doc_id).unwrap().watermarks_hidden(), "watermarks shown after click");
    let shown = wait_text(&mut h);
    assert!(shown.contains("Yuntu"), "watermark text extracted after toggling on: {shown}");

    // Toggle watermarks OFF again.
    h.get_by_label("Show watermarks").click();
    h.run_steps(4);
    assert!(h.state().session.get(doc_id).unwrap().watermarks_hidden(), "watermarks hidden again");
    let hidden_again = wait_text(&mut h);
    assert!(!hidden_again.contains("Yuntu"), "watermark omitted again: {hidden_again}");
}

#[test]
fn history_navigation_works_from_canvas_focus_mouse_buttons_and_link_keeps_centering() {
    let p1 = "BT /F1 12 Tf 100 700 Td (Page one link) Tj ET";
    let p2 = "BT /F1 12 Tf 100 700 Td (Page two) Tj ET";
    let p3 = "BT /F1 12 Tf 100 700 Td (Page three target) Tj ET";
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R] /Count 3 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 9 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{p1}\nendstream", p1.len()),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 6 0 R /Resources << /Font << /F1 9 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{p2}\nendstream", p2.len()),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 8 0 R /Resources << /Font << /F1 9 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{p3}\nendstream", p3.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ]);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "nav.pdf", None, pdf).unwrap();
    h.run_steps(4);

    // Zoom in and center horizontally, then click the PDF canvas so the canvas holds focus.
    {
        let v = &mut h.state_mut().views[0];
        v.view.fit = pdfcraft_ui_egui::canvas::Fit::None;
        v.view.zoom = 1.35;
    }
    h.run_steps(4);
    let vp = h.state().views[0].viewport_rect();
    let page_rect = h.state().views[0].page_screen_rect(0).expect("page 0 placed");
    assert!(page_rect.width() > vp.width());
    h.state_mut().views[0].view.offset.0 += f64::from(page_rect.center().x - vp.center().x);
    h.run_steps(4);
    let centered_x = h.state().views[0].view.offset.0;

    // Click inside the PDF canvas to focus it.
    let center = vp.center();
    h.input_mut().events.push(egui::Event::PointerMoved(center));
    h.input_mut().events.push(egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(2);
    h.input_mut().events.push(egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(2);

    // Follow a zoom-preserving `/XYZ 54 700 null` link from page 0 to page 2.
    let doc_id = h.state().views[0].id;
    let info = h.state().session.get(doc_id).unwrap().info.clone();
    h.state_mut().views[0].go_to_dest(2, pdfcraft_render::DestView::Xyz { left: Some(54.0), top: Some(700.0), zoom: None }, &info);
    h.run_steps(4);
    assert_eq!(h.state().views[0].current(), 2, "link jumped to page 3");
    assert!(
        (h.state().views[0].view.offset.0 - centered_x).abs() < 2.0,
        "following /XYZ link preserves horizontal centering: expected {centered_x}, got {}",
        h.state().views[0].view.offset.0
    );

    // Alt+Left and Alt+Right must work even while the PDF canvas holds focus.
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowLeft);
    h.run_steps(3);
    assert_eq!(h.state().views[0].current(), 0, "Alt+Left returns to page 1 from focused canvas");
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowRight);
    h.run_steps(3);
    assert_eq!(h.state().views[0].current(), 2, "Alt+Right goes forward to page 3 from focused canvas");

    // Mouse Back (Extra1) and Forward (Extra2) side buttons navigate view history.
    for (btn, expected, label) in [
        (egui::PointerButton::Extra1, 0usize, "Mouse Back returns to page 1"),
        (egui::PointerButton::Extra2, 2usize, "Mouse Forward goes forward to page 3"),
    ] {
        h.input_mut().events.push(egui::Event::PointerButton { pos: center, button: btn, pressed: true, modifiers: egui::Modifiers::NONE });
        h.run_steps(2);
        h.input_mut().events.push(egui::Event::PointerButton { pos: center, button: btn, pressed: false, modifiers: egui::Modifiers::NONE });
        h.run_steps(2);
        assert_eq!(h.state().views[0].current(), expected, "{label}");
    }
}

#[test]
fn bookmarks_follow_current_page_auto_expands_nested_hierarchy() {
    // 6-page PDF with two collapsed top-level parts, including a 3-level nested branch on page 5.
    let page_stream = "BT /F1 12 Tf 72 700 Td (Section page) Tj ET";
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] /Count 6 >>".to_string(),
    ];
    for _ in 0..6 {
        objs.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 9 0 R /Resources << /Font << /F1 16 0 R >> >> >>".to_string());
    }
    objs.push(format!("<< /Length {} >>\nstream\n{page_stream}\nendstream", page_stream.len())); // 9
    // Outlines root (10): children Part I (11, collapsed: Count -1), Part II (13, collapsed: Count -1)
    objs.push("<< /Type /Outlines /First 11 0 R /Last 13 0 R /Count 2 >>".to_string()); // 10
    objs.push("<< /Title (Part I) /Parent 10 0 R /Next 13 0 R /First 12 0 R /Last 12 0 R /Count -1 /Dest [3 0 R /Fit] >>".to_string()); // 11 -> page 0
    objs.push("<< /Title (Section 1.1) /Parent 11 0 R /Dest [4 0 R /Fit] >>".to_string()); // 12 -> page 1
    objs.push("<< /Title (Part II) /Parent 10 0 R /Prev 11 0 R /First 14 0 R /Last 14 0 R /Count -1 /Dest [6 0 R /Fit] >>".to_string()); // 13 -> page 3
    objs.push("<< /Title (Chapter 2) /Parent 13 0 R /First 15 0 R /Last 15 0 R /Count -1 /Dest [6 0 R /Fit] >>".to_string()); // 14 -> page 3
    objs.push("<< /Title (2.1 Deep Topic) /Parent 14 0 R /Dest [7 0 R /Fit] >>".to_string()); // 15 -> page 4
    objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string()); // 16
    let pdf = build_pdf(&objs);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "outline_follow.pdf", None, pdf).unwrap();
    h.run_steps(4);

    assert!(!h.state().bookmarks_follow, "follow mode starts disabled");
    assert!(h.query_by_label_contains("2.1 Deep Topic").is_none(), "deep child starts collapsed");

    // Jump to page 5 while follow is OFF: nested ancestors stay collapsed.
    h.state_mut().views[0].go_to_page(4);
    h.run_steps(4);
    assert!(h.query_by_label_contains("2.1 Deep Topic").is_none(), "collapsed while follow is off");

    // Enable Follow current page: ancestors (Part II -> Chapter 2) auto-expand and reveal 2.1 Deep Topic.
    h.get_by_label("Follow current page").click();
    h.run_steps(4);
    assert!(h.state().bookmarks_follow, "follow toggle enabled");
    assert!(h.query_by_label_contains("2.1 Deep Topic").is_some(), "deep child auto-expanded on follow enable");

    // Navigate to page 2: Part I auto-expands and reveals Section 1.1.
    h.state_mut().views[0].go_to_page(1);
    h.run_steps(4);
    assert!(h.query_by_label_contains("Section 1.1").is_some(), "Part I auto-expanded when navigating to page 2");

    // Collapse all and turn Follow OFF, then jump to page 5: deep child stays collapsed.
    h.get_by_label("Collapse all bookmarks").click();
    h.run_steps(2);
    h.get_by_label("Follow current page").click();
    h.run_steps(2);
    assert!(!h.state().bookmarks_follow, "follow toggle disabled");
    h.state_mut().views[0].go_to_page(4);
    h.run_steps(4);
    assert!(h.query_by_label_contains("2.1 Deep Topic").is_none(), "stays collapsed after follow disabled");
}

#[test]
fn toolbar_position_persists_across_restart_home_and_docking() {
    use craft::behavior::DockSide;
    use craft::behavior::dock::{Action, DockPlacement, PanelPlace, Permissions, Target};
    use egui::accesskit::Role;
    use pdfcraft_ui_egui::side_panels::PanelId;
    use std::sync::Arc;

    let pdf = pdfcraft_engine::Session::new().create_from_text("t", "Sample review document").unwrap().to_vec();

    // 1. Floating toolbar moved to a custom (x, y) — even starting from a wide stale rect left
    //    behind by floating out of a Top dock — heals its size, survives Home <-> Document, and
    //    reopens at the exact saved (x, y) after restart.
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "toolbar_pos.pdf", None, pdf.clone()).unwrap();
    h.run_steps(4);

    let custom_min = egui::pos2(373.0, 160.0);
    // Simulate a stale wide horizontal rect (as left after tearing off from Split::Top).
    let stale_wide = egui::Rect::from_min_size(custom_min, egui::vec2(480.0, 40.0));
    Arc::make_mut(&mut h.state_mut().dock)
        .apply(Action::move_floating(PanelId::Toolbar, stale_wide), false, |_| Permissions::ALL)
        .expect("move floating toolbar");
    h.run_steps(4);

    let bar_rect = h.get_by_role_and_label(Role::Toolbar, "Toolbar").rect();
    assert!((bar_rect.left() - custom_min.x).abs() < 4.0, "custom x kept: {bar_rect:?}");
    // FloatingGroup places the grip chrome above Role::Toolbar, so the rail's top sits below `custom_min.y`.
    assert!(bar_rect.top() >= custom_min.y && bar_rect.top() - custom_min.y < 60.0, "custom y kept: {bar_rect:?}");
    let stored = h.state().dock.layout().floating.iter().find(|w| w.contains(&PanelId::Toolbar)).expect("floating toolbar").rect;
    assert!(stored.width() < 120.0, "stale 480px width healed to fitted 1-column rail width: {stored:?}");

    // Opening and closing All tools must not shift a toolbar placed far out over the page.
    let far_right = egui::Rect::from_min_size(egui::pos2(760.0, 180.0), stored.size());
    Arc::make_mut(&mut h.state_mut().dock)
        .apply(Action::move_floating(PanelId::Toolbar, far_right), false, |_| Permissions::ALL)
        .expect("move toolbar right");
    h.run_steps(4);
    h.state_mut().set_left_open(true);
    h.run_steps(4);
    h.state_mut().set_left_open(false);
    h.run_steps(4);
    let after_tools = h.get_by_role_and_label(Role::Toolbar, "Toolbar").rect();
    assert!((after_tools.left() - 760.0).abs() < 4.0, "opening/closing Tools kept custom x=760: {after_tools:?}");

    // Move back to custom_min, snapshot settings, restart on Home, then open a document.
    Arc::make_mut(&mut h.state_mut().dock)
        .apply(Action::move_floating(PanelId::Toolbar, egui::Rect::from_min_size(custom_min, stored.size())), false, |_| Permissions::ALL)
        .expect("move toolbar to custom_min");
    h.run_steps(4);
    let saved_bar = h.get_by_role_and_label(Role::Toolbar, "Toolbar").rect();
    let saved_floating = h.state().settings_snapshot();

    let mut restored = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&saved_floating);
        app
    });
    // Start on Home first (where Bookmarks is temporarily hidden), then open a PDF.
    restored.run_steps(4);
    let ctx2 = restored.ctx.clone();
    restored.state_mut().open_bytes(&ctx2, "reopened.pdf", None, pdf.clone()).unwrap();
    restored.run_steps(4);
    let restored_bar = restored.get_by_role_and_label(Role::Toolbar, "Toolbar").rect();
    assert!(
        (restored_bar.left() - saved_bar.left()).abs() < 2.0 && (restored_bar.top() - saved_bar.top()).abs() < 2.0,
        "floating toolbar restored at exact saved position {saved_bar:?}, got {restored_bar:?}"
    );

    // 2. Docking toolbar to Split::Top persists across restart (Home -> Document).
    Arc::make_mut(&mut restored.state_mut().dock)
        .apply(Action::move_panel(PanelId::Toolbar, Target::at(PanelId::Document, DockPlacement::Split(DockSide::Top))), false, |_| Permissions::ALL)
        .expect("dock toolbar at top");
    restored.run_steps(4);
    assert!(matches!(restored.state().dock.layout().place(&PanelId::Toolbar), Some(PanelPlace::Node(_))), "toolbar docked in split tree");
    let saved_docked = restored.state().settings_snapshot();

    let mut docked_restored = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&saved_docked);
        app
    });
    docked_restored.run_steps(4);
    let ctx3 = docked_restored.ctx.clone();
    docked_restored.state_mut().open_bytes(&ctx3, "reopened_top.pdf", None, pdf).unwrap();
    docked_restored.run_steps(4);
    assert!(
        matches!(docked_restored.state().dock.layout().place(&PanelId::Toolbar), Some(PanelPlace::Node(_))),
        "docked toolbar placement survives restart"
    );
    let top_bar = docked_restored.get_by_role_and_label(Role::Toolbar, "Toolbar").rect();
    assert!(top_bar.width() > top_bar.height(), "top-docked toolbar stays horizontal: {top_bar:?}");
}

#[test]
fn search_sidebar_scrolls_with_wheel_steps_and_initializes_cleanly() {
    use egui::accesskit::Role;

    // 30-page PDF with 1 unique match per page (30 instances total -> overflows sidebar vertically).
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!("<< /Type /Pages /Kids [{}] /Count 30 >>", (0..30).map(|i| format!("{} 0 R", 3 + i * 2)).collect::<Vec<_>>().join(" ")),
    ];
    let font_obj = 3 + 30 * 2;
    for i in 0..30 {
        let page_obj = 3 + i * 2;
        let stream_obj = page_obj + 1;
        objs.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {stream_obj} 0 R /Resources << /Font << /F1 {font_obj} 0 R >> >> >>"
        ));
        let stream = format!("BT /F1 12 Tf 72 700 Td (Register section {i:02} CFMU_HIT_{i:02} detail line) Tj ET");
        objs.push(format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()));
    }
    objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
    let pdf = build_pdf(&objs);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 620.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "search_scroll.pdf", None, pdf).unwrap();
    h.run_steps(4);

    // Switching directly to Search panel when `view.find` is None must render the Search UI cleanly (never blank).
    assert!(h.state().views[0].find.is_none());
    h.state_mut().choose_right_panel(Some(pdfcraft_ui_egui::RightPanel::Search));
    h.run_steps(3);
    h.get_by_label("What word or phrase would you like to search for?");
    assert!(h.state().views[0].find.is_some(), "opening Search panel initializes Find state");

    // Search for "CFMU_HIT" -> 30 instances across 30 pages.
    h.state_mut().views[0].find.as_mut().unwrap().query = "CFMU_HIT".into();
    for _ in 0..400 {
        h.run_steps(2);
        if h.state().views[0].find.as_ref().is_some_and(|f| f.matches.len() == 30) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.run_steps(3);
    assert_eq!(h.state().views[0].find.as_ref().unwrap().matches.len(), 30);
    h.get_by_label("30 instances");

    // Results list must own a bounded scrollable viewport (virtualized; match 29 starts off-screen).
    let list_rect = h.get_by_role_and_label(Role::List, "Search results").rect();
    assert!(list_rect.bottom() <= 625.0 && list_rect.height() > 100.0, "bounded list viewport: {list_rect:?}");
    let first_before = h.get_by_label_contains("Register section 00").rect();
    assert!(h.query_by_label_contains("Register section 29").is_none(), "last result starts below viewport");

    // Mouse wheel down over the Search results list must scroll the list smoothly.
    let wheel_pos = list_rect.center();
    h.hover_at(wheel_pos);
    for _ in 0..24 {
        h.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -180.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
            source: egui::MouseWheelSource::Unknown,
        });
        h.run_steps(2);
    }
    assert!(
        h.query_by_label_contains("Register section 00").is_none_or(|n| n.rect().top() < first_before.top() - 20.0),
        "wheel scroll moved first result upward/out of view"
    );
    assert!(
        h.query_by_label_contains("Register section 25").is_some()
            || h.query_by_label_contains("Register section 28").is_some()
            || h.query_by_label_contains("Register section 29").is_some(),
        "wheel scroll revealed deep results near the end"
    );

    // Next match / Previous match buttons step cleanly and reveal the active match.
    h.get_by_label("Next match").click();
    h.run_steps(3);
    assert_eq!(h.state().views[0].find.as_ref().unwrap().matches.current(), Some(1));
    assert_eq!(h.state().views[0].current(), 1);
    h.get_by_label("Previous match").click();
    h.run_steps(3);
    assert_eq!(h.state().views[0].find.as_ref().unwrap().matches.current(), Some(0));
    assert_eq!(h.state().views[0].current(), 0);

    // Clicking an already-selected result after scrolling away in the PDF jumps back to it.
    h.state_mut().views[0].go_to_page(15);
    h.run_steps(3);
    assert_eq!(h.state().views[0].current(), 15);
    h.get_by_label_contains("Register section 00").click();
    h.run_steps(3);
    assert_eq!(h.state().views[0].current(), 0, "clicking already-selected match returns to page 1");
}

#[test]
fn clicking_pdf_comment_auto_follows_and_reveals_in_comments_panel() {
    use egui::accesskit::Role;
    use pdfcraft_ui_egui::QuickTool;

    // Build a 2-page PDF: 1 square comment on page 1, and 23 square comments on page 2 so the
    // Comments panel list overflows vertically in a 620px-tall window.
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [5 0 R] >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [{}] >>",
            (0..23).map(|i| format!("{} 0 R", 6 + i)).collect::<Vec<_>>().join(" ")
        ),
        "<< /Type /Annot /Subtype /Square /Rect [80 640 220 700] /C [1 0 0] /Border [0 0 2] /F 4 /T (Alice) /Contents (First page anchor note) >>"
            .to_string(),
    ];
    for i in 0..23 {
        let (x0, y0, x1, y1, text) = if i == 22 {
            (80, 540, 220, 600, "Deep target note 22".to_string())
        } else {
            let y = 740 - i * 26;
            (320, y, 420, y + 18, format!("Page two filler note {i:02}"))
        };
        objs.push(format!(
            "<< /Type /Annot /Subtype /Square /Rect [{x0} {y0} {x1} {y1}] /C [0 0.4 0.8] /Border [0 0 2] /F 4 /T (Bob) /Contents ({text}) >>"
        ));
    }
    let pdf = build_pdf(&objs);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 620.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.auto_tool_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "comment_follow.pdf", None, pdf).unwrap();
    h.run_steps(4);
    assert_eq!(h.state().quick_tool, QuickTool::Auto);

    let click_canvas = |h: &mut Harness<'static, PdfCraftApp>, p: egui::Pos2| {
        h.hover_at(p);
        h.run_steps(1);
        h.drag_at(p);
        h.run_steps(1);
        h.drop_at(p);
        h.run_steps(6);
    };

    let annot_center = |h: &Harness<'static, PdfCraftApp>, contents: &str| -> ((usize, usize), egui::Pos2) {
        let view = &h.state().views[0];
        let info = &h.state().session.get(view.id).unwrap().info;
        let a = info.annotations.iter().find(|a| a.contents.as_deref() == Some(contents)).expect("target annotation");
        let xf = view.page_xform(a.page).expect("target page on screen");
        ((a.page, a.index), xf.user_rect(info, a.page, a.rect).center())
    };

    // Part A: In Auto mode, clicking a comment whose page group is collapsed unfolds it and reveals the card.
    h.state_mut().views[0].session.comments.panel.collapsed_pages = vec![0, 1];
    h.run_steps(3);
    assert!(h.query_by_label_contains("First page anchor note").is_none(), "collapsed page hides card");

    let (first_key, first_pos) = annot_center(&h, "First page anchor note");
    click_canvas(&mut h, first_pos);
    assert_eq!(h.state().views[0].session.comments.selection(), vec![first_key]);
    assert!(!h.state().views[0].session.comments.panel.collapsed_pages.contains(&0), "clicking comment unfolded its collapsed page group");
    let list_rect = h.get_by_role_and_label(Role::Tree, "Comments").rect();
    let first_card = h.get_by_label_contains("First page anchor note").rect();
    assert!(
        first_card.height() > 10.0 && first_card.top() >= list_rect.top() - 2.0 && first_card.bottom() <= list_rect.bottom() + 2.0,
        "first card {first_card:?} visible inside Comments list {list_rect:?}"
    );

    // Part B: In Select mode, clicking a comment scrolled off-screen at the bottom reveals and scrolls its card in.
    h.state_mut().views[0].session.comments.panel.collapsed_pages.clear();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Deep target note 22").is_none(), "deep card starts scrolled below the Comments panel viewport");

    h.get_by_label("Select").click();
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::Select);

    h.state_mut().views[0].go_to_page(1);
    h.run_steps(4);
    // Part B: Clicking a middle comment centres its card vertically inside the Comments panel viewport.
    let (mid_key, mid_pos) = annot_center(&h, "Page two filler note 11");
    click_canvas(&mut h, mid_pos);
    h.run_steps(4);
    assert_eq!(h.state().views[0].session.comments.selection(), vec![mid_key]);
    let list_rect = h.get_by_role_and_label(Role::Tree, "Comments").rect();
    let mid_card = h.get_by_label_contains("Page two filler note 11").rect();
    assert!(
        (mid_card.center().y - list_rect.center().y).abs() < 24.0
            && mid_card.top() > list_rect.top() + 40.0
            && mid_card.bottom() < list_rect.bottom() - 40.0,
        "middle card {mid_card:?} centered vertically inside Comments list {list_rect:?}"
    );

    // Part C: Clicking the last comment clamps cleanly inside the bottom of the Comments panel viewport.
    let (deep_key, deep_pos) = annot_center(&h, "Deep target note 22");
    click_canvas(&mut h, deep_pos);
    h.run_steps(4);
    assert_eq!(h.state().views[0].session.comments.selection(), vec![deep_key]);
    let list_rect = h.get_by_role_and_label(Role::Tree, "Comments").rect();
    let deep_card = h.get_by_label_contains("Deep target note 22").rect();
    assert!(
        deep_card.height() > 10.0 && deep_card.top() >= list_rect.top() - 2.0 && deep_card.bottom() <= list_rect.bottom() + 2.0,
        "deep card {deep_card:?} scrolled into Comments list {list_rect:?}"
    );
}

#[test]
fn auto_tool_defaults_active_pans_on_blank_and_selects_over_text() {
    use pdfcraft_ui_egui::QuickTool;

    // Upstream-compatible default without `auto_tool_default` remains Select.
    let plain_app = new_app();
    assert_eq!(plain_app.quick_tool, QuickTool::Select);

    let page_stream = "BT /F1 18 Tf 72 680 Td (Hello auto pointer world) Tj ET\n";
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{page_stream}endstream", page_stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ]);

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app.review_layout_default = true;
        app.auto_tool_default = true;
        app.apply_settings(&pdfcraft_ui_egui::settings::PdfCraftSettings::default());
        app
    });
    h.run_steps(4);
    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "auto_tool.pdf", None, pdf).unwrap();
    h.state_mut().set_option(&ctx, "zoom", "200").unwrap();
    h.run_steps(4);

    assert_eq!(h.state().quick_tool, QuickTool::Auto);
    assert_eq!(h.state().default_pointer_tool(), QuickTool::Auto);
    h.get_by_label("Auto (Select / Hand)");
    h.get_by_label("Select");
    h.get_by_label("Hand");

    // Wait for the async text layer so glyph hit-testing is live.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        h.run_steps(2);
        if h.state().views[0].glyph_screen_pos(0, 0).is_some() && h.state().views[0].glyph_screen_pos(0, 10).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let first_glyph = h.state().views[0].glyph_screen_pos(0, 0).expect("first glyph position");
    let viewport = h.state().views[0].viewport_rect();
    let blank_start = egui::pos2(viewport.center().x, (first_glyph.y + 120.0).min(viewport.bottom() - 40.0));
    assert!(blank_start.y > first_glyph.y + 40.0, "blank point sits well below text line: {blank_start:?} vs {first_glyph:?}");

    let drag_canvas = |h: &mut Harness<'static, PdfCraftApp>, from: egui::Pos2, to: egui::Pos2| {
        h.hover_at(from);
        h.run_steps(1);
        h.drag_at(from);
        h.run_steps(1);
        for k in 1..=4 {
            h.hover_at(from + (to - from) * (k as f32 / 4.0));
            h.run_steps(1);
        }
        h.drop_at(to);
        h.run_steps(4);
    };

    // Dragging on blank space pans like Hand and does not select text.
    let page_before_pan = h.state().views[0].page_screen_rect(0).expect("page rect before pan");
    drag_canvas(&mut h, blank_start, blank_start + egui::vec2(0.0, -80.0));
    let page_after_pan = h.state().views[0].page_screen_rect(0).expect("page rect after pan");
    assert!(
        (page_after_pan.top() - page_before_pan.top()).abs() > 20.0,
        "dragging blank space in Auto mode panned page: before={page_before_pan:?}, after={page_after_pan:?}"
    );
    assert!(h.state().views[0].selected_text().is_none_or(|t| t.is_empty()), "blank drag selects no text");

    // Dragging across text in Auto mode selects text without panning.
    h.state_mut().views[0].go_to_page(0);
    h.run_steps(4);
    let page_before_sel = h.state().views[0].page_screen_rect(0).expect("page rect before select");
    let g0 = h.state().views[0].glyph_screen_pos(0, 0).expect("glyph 0");
    let g10 = h.state().views[0].glyph_screen_pos(0, 10).expect("glyph 10");
    drag_canvas(&mut h, g0, g10);
    let page_after_sel = h.state().views[0].page_screen_rect(0).expect("page rect after select");
    let selected = h.state().views[0].selected_text().unwrap_or_default();
    assert!(selected.contains("Hello"), "dragging text in Auto mode selected text: {selected:?}");
    assert!(
        (page_after_sel.top() - page_before_sel.top()).abs() < 2.0,
        "dragging text in Auto mode did not pan: before={page_before_sel:?}, after={page_after_sel:?}"
    );

    // Plain single-click on blank space clears the text selection.
    let blank_click = egui::pos2(viewport.center().x, (g0.y + 120.0).min(viewport.bottom() - 40.0));
    h.hover_at(blank_click);
    h.run_steps(1);
    h.drag_at(blank_click);
    h.run_steps(1);
    h.drop_at(blank_click);
    h.run_steps(3);
    assert!(h.state().views[0].selected_text().is_none_or(|t| t.is_empty()), "plain click on blank space clears selection");

    // Clicking Hand switches to Hand, where dragging over text pans instead of selecting.
    h.get_by_label("Hand").click();
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::Hand);
    let page_before_hand = h.state().views[0].page_screen_rect(0).expect("page rect before hand drag");
    let g0 = h.state().views[0].glyph_screen_pos(0, 0).expect("glyph 0 for hand drag");
    drag_canvas(&mut h, g0, g0 + egui::vec2(0.0, -70.0));
    let page_after_hand = h.state().views[0].page_screen_rect(0).expect("page rect after hand drag");
    assert!((page_after_hand.top() - page_before_hand.top()).abs() > 20.0, "Hand tool pans even when drag starts over text");
    assert!(h.state().views[0].selected_text().is_none_or(|t| t.is_empty()), "Hand tool selects no text");

    // Switching to Select and back to Auto updates quick_tool and default_pointer_tool.
    h.get_by_label("Select").click();
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::Select);
    assert_eq!(h.state().default_pointer_tool(), QuickTool::Select);

    h.get_by_label("Auto (Select / Hand)").click();
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::Auto);
    assert_eq!(h.state().default_pointer_tool(), QuickTool::Auto);

    // Putting down EditText returns to Auto when Auto is the preferred pointer tool.
    h.state_mut().execute(&ctx, "edit.replace");
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::EditText);
    h.state_mut().execute(&ctx, "view.read_mode");
    h.run_steps(2);
    assert_eq!(h.state().quick_tool, QuickTool::Auto, "leaving EditText via Read mode restores Auto");
}
