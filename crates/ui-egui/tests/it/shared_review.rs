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
