//! Regression tests for background tab trimming, cold hibernation/wake, and texture reclamation on close.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use craft::pages::ui::PageView;
use egui_kittest::Harness;

fn temp_pdf_files(count: usize) -> (PathBuf, Vec<(String, PathBuf, Vec<u8>)>) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pdfcraft-tab-memory-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let mut files = Vec::with_capacity(count);
    for i in 0..count {
        let name = format!("doc_{i}.pdf");
        let path = dir.join(&name);
        let bytes = crate::support::fixtures::pdf_pages(4);
        std::fs::write(&path, &bytes).expect("write temp pdf");
        files.push((name, path, bytes));
    }
    (dir, files)
}

#[test]
fn background_tabs_trim_and_hibernate_and_closing_reclaims_texture_stores() {
    let (dir, files) = temp_pdf_files(4);
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = crate::control::new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app
    });

    let ctx = h.ctx.clone();
    let mut tabs = Vec::with_capacity(files.len());
    for (name, path, bytes) in &files {
        let path_str = path.to_string_lossy().into_owned();
        h.state_mut().open_bytes(&ctx, name, Some(path_str), bytes.clone()).expect("open tab");
        crate::support::settle(&mut h);
        h.run_steps(4);
        let idx = h.state().views.len() - 1;
        let view = &h.state().views[idx];
        let owner = view.page_view_owner().expect("page view owner captured after rendering");
        tabs.push((view.id, owner));
    }

    // Active tab keeps live uploaded textures; background tabs are trimmed and cold-hibernated.
    let (_active_doc, active_owner) = tabs[3];
    let (_, active_bytes) = PageView::peek_stored_textures(&ctx, active_owner).expect("active store exists");
    assert!(active_bytes > 0, "active tab should hold uploaded page textures");
    for (idx, &(doc_id, bg_owner)) in tabs.iter().take(3).enumerate() {
        let view = &h.state().views[idx];
        assert!(view.is_background_trimmed(), "background tab {idx} should be trimmed");
        assert!(h.state().session.get(doc_id).unwrap().is_hibernated(), "background tab {idx} should be hibernated");
        let (entries, _) = PageView::peek_stored_textures(&ctx, bg_owner).expect("bg store keeps preview slot");
        assert!(entries <= 1, "background tab {idx} should retain at most 1 preview texture, got {entries}");
    }

    // Switching back to tab 0 automatically wakes the document and places visible pages.
    h.state_mut().active = Some(0);
    h.run_steps(4);
    crate::support::settle(&mut h);
    let doc0 = tabs[0].0;
    assert!(!h.state().session.get(doc0).unwrap().is_hibernated(), "reactivated tab 0 should wake");
    assert!(!h.state().views[0].visible_page_rects().is_empty(), "reactivated tab 0 should render visible pages");

    // Closing tabs 3, 2, and 1 removes their stores entirely from egui::Context.
    for idx in (1..4).rev() {
        h.state_mut().request_close_tab(&ctx, idx);
    }
    h.run_steps(3);
    assert_eq!(h.state().views.len(), 1);
    assert_eq!(h.state().session.docs().len(), 1);
    for &(_, closed_owner) in tabs.iter().skip(1) {
        assert_eq!(PageView::peek_stored_textures(&ctx, closed_owner), None, "closed tab texture store must be removed");
    }

    // Closing the final tab removes its store and empties both views and session docs.
    h.state_mut().request_close_tab(&ctx, 0);
    h.run_steps(3);
    assert!(h.state().views.is_empty());
    assert!(h.state().session.docs().is_empty());
    assert_eq!(PageView::peek_stored_textures(&ctx, tabs[0].1), None, "final closed tab texture store must be removed");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fast_wheel_scroll_keeps_active_pages_populated_and_still_trims_on_tab_switch() {
    let (dir, files) = temp_pdf_files(2);
    let large_path = dir.join("doc_12.pdf");
    let large_bytes = crate::support::fixtures::pdf_pages(12);
    std::fs::write(&large_path, &large_bytes).expect("write 12-page pdf");

    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = crate::control::new_app();
        app.set_option(&cc.egui_ctx, "language", "en").unwrap();
        app
    });

    let ctx = h.ctx.clone();
    h.state_mut().open_bytes(&ctx, "doc_12.pdf", Some(large_path.to_string_lossy().into_owned()), large_bytes).expect("open 12-page tab");
    crate::support::settle(&mut h);
    h.run_steps(4);

    let owner0 = h.state().views[0].page_view_owner().expect("owner captured for doc_12");
    let doc0 = h.state().views[0].id;
    let initial_page = h.state().views[0].current();
    let vp = h.state().views[0].viewport_rect().center();
    h.input_mut().events.extend([egui::Event::ModifiersChanged(egui::Modifiers::NONE), egui::Event::PointerMoved(vp)]);
    h.step();

    for _ in 0..25 {
        h.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -5.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
            source: egui::MouseWheelSource::Unknown,
        });
        h.step();
    }
    crate::support::settle(&mut h);
    h.run_steps(4);

    let scrolled_page = h.state().views[0].current();
    assert!(scrolled_page > initial_page, "fast wheel scroll should advance page ({initial_page} -> {scrolled_page})");
    assert!(!h.state().views[0].visible_page_rects().is_empty(), "visible page rects remain populated after fast wheel scroll");
    let (_, active_bytes) = PageView::peek_stored_textures(&ctx, owner0).expect("active store exists");
    assert!(active_bytes > 0, "active tab holds uploaded textures after fast wheel scroll");

    let (name1, path1, bytes1) = &files[1];
    h.state_mut().open_bytes(&ctx, name1, Some(path1.to_string_lossy().into_owned()), bytes1.clone()).expect("open second tab");
    crate::support::settle(&mut h);
    h.run_steps(4);

    assert!(h.state().views[0].is_background_trimmed(), "doc_12 tab should be trimmed after switching away");
    assert!(h.state().session.get(doc0).unwrap().is_hibernated(), "doc_12 should be hibernated after switching away");
    let (entries, _) = PageView::peek_stored_textures(&ctx, owner0).expect("bg store keeps preview slot");
    assert!(entries <= 1, "background tab should retain at most 1 preview texture, got {entries}");

    let _ = std::fs::remove_dir_all(&dir);
}
