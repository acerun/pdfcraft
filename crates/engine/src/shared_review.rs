//! Shared review (SMB / shared folder) integration on [`Document`] and [`Session`].

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub use pdfcraft_xfdf::shared_review::{
    OtherReplyWarning, ParsedReviewFile, PendingChanges, PublishPlan, PublishRequest, REVIEW_NS, ReviewCommentItem, ReviewFileInput, ReviewMode,
    ReviewStatusEntry, ReviewThread, ReviewerIdentity, SharedReviewMetadata, SyncPullReport, SyncTracker, XFDF_NS, build_channel_skeleton,
    build_comment_threads, build_description_xhtml, datetime_from_unix, discover_review, email_to_xml_filename, file_uri_to_path,
    format_pdf_date_review, format_review_author, format_rfc2822_review, parse_description_xhtml, parse_pdf_date_review, parse_register_review_js,
    parse_review_xml, parse_rfc2822_review, pending_changes, plan_publish_xml, smb_uri_to_unc, sync_from_review_files,
    sync_from_review_files_with_tracker, xml_escape_ascii,
};

use crate::doc_state::guard;
use crate::document::PendingReviewCache;
use crate::{DocId, Document, EditError, Session};

/// Off-thread result of merging shared-review server XML files into a copy-on-write COS snapshot
/// and building replacement per-page comment summaries for every touched page.
pub struct PreparedPull {
    pub(crate) merged_cos: pdfcraft_cos::Document,
    pub report: SyncPullReport,
    pub(crate) page_summaries: Vec<(usize, Vec<pdfcraft_render::Annotation>)>,
    pub(crate) base_content_generation: u64,
}

/// Merge shared-review XML files into a copy-on-write COS snapshot and compute updated per-page
/// comment summaries for all touched pages, suitable for running on a worker thread.
pub fn prepare_shared_review_pull(
    mut cos: pdfcraft_cos::Document,
    tracker: SyncTracker,
    files: &[ReviewFileInput],
    base_content_generation: u64,
) -> Result<PreparedPull, EditError> {
    let report = guard(|| sync_from_review_files_with_tracker(&mut cos, files, &tracker)).map_err(EditError::Write)?.map_err(EditError::Data)?;

    let changed = report.added > 0 || report.updated > 0 || report.removed > 0;
    let page_summaries = if changed {
        guard(|| {
            let mut out = Vec::with_capacity(report.touched_pages.len());
            for &page in &report.touched_pages {
                if let Ok(page_ref) = pdfcraft_annot::lookup::page_ref(&cos, page) {
                    let summaries = pdfcraft_annot::summaries_for_page(&cos, page, page_ref);
                    out.push((page, crate::comments::summaries_to_annotations(summaries)));
                }
            }
            out
        })
        .map_err(EditError::Write)?
    } else {
        Vec::new()
    };

    Ok(PreparedPull { merged_cos: cos, report, page_summaries, base_content_generation })
}

impl Document {
    /// Shared-review metadata discovered from this PDF's embedded `Collab.registerReview` script,
    /// if any.
    pub fn shared_review(&self) -> Option<&SharedReviewMetadata> {
        self.shared_review.as_ref()
    }

    /// Last synced shared-review tracking state (remote UUIDs and fingerprints).
    pub fn shared_review_sync(&self) -> &SyncTracker {
        &self.shared_review_sync
    }

    /// Fast in-memory count of unpublished additions, edits, and deletions owned by `identity`.
    pub fn shared_review_pending(&self, identity: &ReviewerIdentity) -> PendingChanges {
        let Some(editor) = self.editor.as_ref() else {
            return PendingChanges::default();
        };
        {
            let cache = self.pending_review_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = cache.as_ref()
                && cached.edit_generation == self.generation
                && cached.review_sync_generation == self.review_sync_generation
                && cached.author == identity.author
                && cached.email == identity.email
            {
                return cached.result;
            }
        }
        let result = pending_changes(&editor.cos, identity, &self.shared_review_sync);
        let mut cache = self.pending_review_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *cache = Some(PendingReviewCache {
            edit_generation: self.generation,
            review_sync_generation: self.review_sync_generation,
            author: identity.author.clone(),
            email: identity.email.clone(),
            result,
        });
        result
    }

    /// Cheap copy-on-write clone of the editable COS graph for off-thread publish planning.
    pub fn shared_review_cos_snapshot(&self) -> Option<pdfcraft_cos::Document> {
        self.editor.as_ref().map(|e| e.cos.clone())
    }

    /// Cheap copy-on-write snapshot of the editable COS graph, sync tracker, and content
    /// generation for off-thread shared-review pull preparation.
    pub fn shared_review_pull_snapshot(&self) -> Option<(pdfcraft_cos::Document, SyncTracker, u64)> {
        self.editor.as_ref().map(|e| (e.cos.clone(), self.shared_review_sync.clone(), self.content_generation))
    }
}

impl Session {
    /// Current session timestamp as `(unix_seconds, utc_offset_seconds_east)` using the session's
    /// clock hook (deterministic in tests, local time on native, wall clock on wasm).
    pub fn current_review_time(&self) -> (i64, i32) {
        let unix = self.now().unwrap_or(0);
        let offset = self.local_offset().clamp(-86_399, 86_399) as i32;
        (unix, offset)
    }

    /// Commit an off-thread [`PreparedPull`] into document `id`.
    ///
    /// Returns `Ok(None)` if local edits changed `content_generation` while the background pull was
    /// running; callers should re-run [`prepare_shared_review_pull`] against a fresh snapshot
    /// without re-reading the shared folder.
    ///
    /// Keeps `doc.dirty` unchanged when the document was clean before pulling, so viewing a shared
    /// review PDF and pulling colleagues' comments does not prompt to save the shell PDF.
    pub fn commit_shared_review_pull(&mut self, id: DocId, prepared: PreparedPull) -> Result<Option<SyncPullReport>, EditError> {
        self.ensure_scan_complete(id);
        let (doc, runtime) = self.doc_and_runtime_mut(id)?;
        if doc.editor.is_none() {
            return Err(EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_else(|| "the document is read-only".into())));
        }
        if !(doc.allows_annotation() || doc.allows_modification()) {
            return Err(EditError::NotPermitted("commenting"));
        }
        if doc.content_generation != prepared.base_content_generation {
            return Ok(None);
        }

        let report = prepared.report;
        let changed = report.added > 0 || report.updated > 0 || report.removed > 0;
        doc.shared_review_sync.remote_others = report.remote_others.clone();
        doc.shared_review_sync.remote_mine = report.remote_mine.clone();
        doc.shared_review_sync.mine_fingerprints = report.mine_fingerprints.clone();
        doc.shared_review_sync.synced_once = true;
        doc.shared_review_sync.last_sync_count = report.total_server_items;
        doc.shared_review_sync.last_reviewer_count = report.reviewers;

        if changed {
            if let Some(ed) = doc.editor.as_mut() {
                ed.cos = prepared.merged_cos;
                ed.cos.clear_caches();
                ed.appearances.clear();
                ed.undo.clear();
                ed.redo.clear();
            }
            crate::comments::splice_page_summaries(&mut doc.info.annotations, prepared.page_summaries);
            // Link indexes are positions in /Annots, so comment insertion/deletion can move them.
            doc.links = OnceLock::new();
            let touched_vec: Vec<usize> = report.touched_pages.iter().copied().collect();
            doc.invalidate_comment_pages(runtime, &touched_vec);
            doc.generation += 1;
            doc.content_generation += 1;
            doc.record_impact(crate::EditImpact::comment_visual(touched_vec, !report.glyph_bearing_pages.is_empty()));
        }
        doc.bump_review_sync_generation();
        Ok(Some(report))
    }

    /// Merge shared-review XML files read from the server folder into document `id`.
    ///
    /// Keeps `doc.dirty` unchanged when the document was clean before pulling, so viewing a shared
    /// review PDF and pulling colleagues' comments does not prompt to save the shell PDF.
    pub fn sync_shared_review_pull(&mut self, id: DocId, files: &[ReviewFileInput]) -> Result<SyncPullReport, EditError> {
        self.ensure_scan_complete(id);
        let (cos, tracker, base_gen) = {
            let doc = self.get(id).ok_or(EditError::NoDocument)?;
            let Some(snapshot) = doc.shared_review_pull_snapshot() else {
                return Err(EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_else(|| "the document is read-only".into())));
            };
            if !(doc.allows_annotation() || doc.allows_modification()) {
                return Err(EditError::NotPermitted("commenting"));
            }
            snapshot
        };
        let prepared = prepare_shared_review_pull(cos, tracker, files, base_gen)?;
        match self.commit_shared_review_pull(id, prepared)? {
            Some(report) => Ok(report),
            None => Err(EditError::Invalid("the document changed while syncing shared review comments".into())),
        }
    }

    /// Plan a Read-Modify-Write publish of the current reviewer's comments in document `id` using
    /// the PDF's discovered shared-review metadata.
    pub fn plan_shared_review_publish(
        &self,
        id: DocId,
        identity: &ReviewerIdentity,
        existing_my_xml: Option<&str>,
        other_xmls: &[(String, String)],
        force_delete: bool,
    ) -> Result<PublishPlan, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let meta = doc.shared_review().ok_or_else(|| EditError::Invalid("this document is not a shared review".into()))?;
        self.plan_shared_review_publish_with(id, meta, identity, existing_my_xml, other_xmls, force_delete)
    }

    /// Plan a publish with explicit [`SharedReviewMetadata`] (for example when using an explicit
    /// folder override).
    pub fn plan_shared_review_publish_with(
        &self,
        id: DocId,
        meta: &SharedReviewMetadata,
        identity: &ReviewerIdentity,
        existing_my_xml: Option<&str>,
        other_xmls: &[(String, String)],
        force_delete: bool,
    ) -> Result<PublishPlan, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let Some(editor) = doc.editor.as_ref() else {
            return Err(EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_else(|| "the document is read-only".into())));
        };
        let (unix, offset) = self.current_review_time();
        let now = datetime_from_unix(unix, offset);
        let req = PublishRequest {
            review: meta,
            pdf_name: &doc.name,
            identity,
            existing_my_xml,
            other_xmls,
            tracker: &doc.shared_review_sync,
            now,
            force_delete,
        };
        guard(|| plan_publish_xml(&editor.cos, &req)).map_err(EditError::Write)?.map_err(EditError::Data)
    }

    /// Record that the current reviewer's XML was written to the shared-review server, updating
    /// the document's in-memory sync tracker so unpublished counts return to zero.
    pub fn mark_shared_review_published(
        &mut self,
        id: DocId,
        synced_mine: HashSet<String>,
        mine_fingerprints: HashMap<String, String>,
    ) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        doc.shared_review_sync.remote_mine = synced_mine;
        doc.shared_review_sync.mine_fingerprints = mine_fingerprints;
        doc.shared_review_sync.synced_once = true;
        doc.bump_review_sync_generation();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pdfcraft_cos::{Dict, Object, PdfString, SaveOptions, write_full};

    use super::*;
    use crate::{Edit, Markup, NewAnnotation, ReviewState, Shape, Style};

    fn shared_review_pdf(source_uri: &str) -> Vec<u8> {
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

        let js = format!(
            r#"Collab.registerReview({{
                id: (new String("rev-engine-1")),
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

    #[test]
    fn engine_discovers_pulls_replies_and_publishes_shared_review_comments() {
        let mut session = Session::new().with_clock(|| 1_797_589_800);
        let bytes = Arc::new(shared_review_pdf("smb://fileserver.local/reviews/.adobe/spec__rev-engine-1/"));
        let id = session.open("spec_review.pdf", None, bytes, None).unwrap();
        assert!(session.take_js_errors(id).is_empty(), "Collab.registerReview document script must run without JS errors");

        let doc = session.get(id).unwrap();
        let meta = doc.shared_review().expect("must discover shared review on open");
        assert_eq!(meta.mode, ReviewMode::SharedSmb);
        assert_eq!(meta.server_dir, r"\\fileserver.local\reviews\.adobe\spec__rev-engine-1");
        assert!(crate::commands::is_enabled(crate::commands::command("comment.review_check").unwrap(), &session, Some(id)));
        assert!(crate::commands::is_enabled(crate::commands::command("comment.review_publish").unwrap(), &session, Some(id)));

        // Pull colleague's comment into clean document -> document stays clean (not dirty).
        let alice_xml = r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:00:00 +08:00</lastBuildDate>
<item><title>Highlight Annotation by Alice (alice@example.com)</title>
<guid>0-alice-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Check clock&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:highlight color="#ffd100" coords="50,710,150,710,50,700,150,700" creationdate="D:20261218100000+08'00'" date="D:20261218100000+08'00'" flags="print" intent="Highlight" name="alice-1" opacity="0.4" page="0" rect="50,700,150,710" reftype="R" subject="Highlight" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,596,816,710"/></m:highlight>
</item></channel></rss>"##;
        let report = session
            .sync_shared_review_pull(id, &[ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: alice_xml.into(), is_mine: false }])
            .unwrap();
        assert_eq!(report.added, 1);
        let doc = session.get(id).unwrap();
        assert!(!doc.dirty, "pulling colleagues' comments must not mark a clean shell PDF dirty");
        assert_eq!(doc.info.annotations.len(), 1);
        assert_eq!(doc.info.annotations[0].name.as_deref(), Some("alice-1"));

        // Bob replies to Alice's comment, sets status, and adds his own highlight.
        let bob = ReviewerIdentity::new("Bob", "bob@example.com");
        assert!(doc.shared_review_pending(&bob).is_empty());
        let alice_idx = doc.info.annotations[0].index;
        session
            .apply(id, Edit::ReplyToAnnotation { page: 0, index: alice_idx, text: "Verified in RTL".into(), author: bob.review_author() })
            .unwrap();
        session
            .apply(id, Edit::SetAnnotationStatus { page: 0, index: alice_idx, state: ReviewState::Completed, author: bob.review_author() })
            .unwrap();
        let hl = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[50.0, 610.0, 120.0, 610.0, 50.0, 600.0, 120.0, 600.0]] };
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 0,
                    style: Style::default_for(&hl),
                    shape: hl,
                    contents: "Bob highlight".into(),
                    author: bob.review_author(),
                }),
            )
            .unwrap();

        let pending = session.get(id).unwrap().shared_review_pending(&bob);
        assert_eq!(pending.added, 3);

        let plan = session.plan_shared_review_publish(id, &bob, None, &[("alice.at.example.com.xml".into(), alice_xml.into())], false).unwrap();
        assert_eq!(plan.target_filename, "bob.at.example.com.xml");
        assert_eq!(plan.added.len(), 3);
        let xml = plan.xml.as_deref().expect("must emit bob.at.example.com.xml");
        assert!(xml.contains("Verified in RTL"));
        assert!(xml.contains(r#"inreplyto="alice-1""#));
        assert!(xml.contains(r#"state="Completed""#));
        assert!(!xml.contains("Check clock"), "Alice's comment must NEVER be written to Bob's XML");

        session.mark_shared_review_published(id, plan.synced_mine, plan.mine_fingerprints).unwrap();
        assert!(session.get(id).unwrap().shared_review_pending(&bob).is_empty());

        // Local unpublished edit to Bob's comment survives a pull, and pulling new remote comments
        // clears undo history so undo cannot drop pulled comments while tracked.
        let bob_idx = session.get(id).unwrap().info.annotations.iter().find(|a| a.contents.as_deref() == Some("Bob highlight")).unwrap().index;
        session.apply(id, Edit::SetAnnotationContents { page: 0, index: bob_idx, text: "Bob local edit".into() }).unwrap();
        let alice_xml_2 = r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:15:00 +08:00</lastBuildDate>
<item><title>Highlight Annotation by Alice (alice@example.com)</title>
<guid>0-alice-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Check clock&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:highlight color="#ffd100" coords="50,710,150,710,50,700,150,700" creationdate="D:20261218100000+08'00'" date="D:20261218100000+08'00'" flags="print" intent="Highlight" name="alice-1" opacity="0.4" page="0" rect="50,700,150,710" reftype="R" subject="Highlight" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,596,816,710"/></m:highlight>
</item>
<item><title>Note by Alice (alice@example.com)</title>
<guid>0-alice-2</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Second note&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:15:00 +08:00</pubDate>
<m:text color="#ffd100" creationdate="D:20261218101500+08'00'" date="D:20261218101500+08'00'" flags="print" name="alice-2" page="0" rect="100,600,124,624" subject="Sticky Note" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item></channel></rss>"##;
        let rep2 = session
            .sync_shared_review_pull(
                id,
                &[
                    ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: alice_xml_2.into(), is_mine: false },
                    ReviewFileInput { filename: "bob.at.example.com.xml".into(), xml: xml.to_owned(), is_mine: true },
                ],
            )
            .unwrap();
        assert_eq!(rep2.added, 1);
        assert!(matches!(session.undo(id), Err(EditError::NothingToUndo)));
        let doc_after = session.get(id).unwrap();
        assert!(doc_after.info.annotations.iter().any(|a| a.contents.as_deref() == Some("Bob local edit")));
        assert_eq!(doc_after.shared_review_pending(&bob).updated, 1);
    }

    #[test]
    fn shared_review_pending_memoizes_and_invalidates() {
        let mut session = Session::new().with_clock(|| 1_797_589_800);
        let bytes = Arc::new(shared_review_pdf("smb://fileserver.local/reviews/.adobe/spec__rev-engine-1/"));
        let id = session.open("spec_review.pdf", None, bytes, None).unwrap();
        let bob = ReviewerIdentity::new("Bob", "bob@example.com");
        let alice = ReviewerIdentity::new("Alice", "alice@example.com");

        // Repeated calls with unchanged state return identical results and populate the cache.
        {
            let doc = session.get(id).unwrap();
            assert!(doc.pending_review_cache.lock().unwrap().is_none());
            let first = doc.shared_review_pending(&bob);
            let second = doc.shared_review_pending(&bob);
            assert_eq!(first, PendingChanges::default());
            assert_eq!(second, first);
            let cached = doc.pending_review_cache.lock().unwrap();
            let entry = cached.as_ref().expect("cache must be populated");
            assert_eq!(entry.edit_generation, doc.generation);
            assert_eq!(entry.review_sync_generation, doc.review_sync_generation);
            assert_eq!(entry.author, bob.author);
            assert_eq!(entry.email, bob.email);
            assert_eq!(entry.result, first);
        }

        // Annotation edit bumps `generation` and invalidates the cached pending count.
        let hl = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[50.0, 610.0, 120.0, 610.0, 50.0, 600.0, 120.0, 600.0]] };
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 0,
                    style: Style::default_for(&hl),
                    shape: hl,
                    contents: "Bob highlight".into(),
                    author: bob.review_author(),
                }),
            )
            .unwrap();
        let after_edit = session.get(id).unwrap().shared_review_pending(&bob);
        assert_eq!(after_edit, PendingChanges { added: 1, updated: 0, deleted: 0 });
        assert_eq!(session.get(id).unwrap().shared_review_pending(&bob), after_edit);
        // Different reviewer identity must not reuse Bob's cached pending count.
        assert_eq!(session.get(id).unwrap().shared_review_pending(&alice), PendingChanges::default());
        assert_eq!(session.get(id).unwrap().shared_review_pending(&bob), after_edit);

        // Pulling Bob's already-present annotation updates `shared_review_sync` without modifying
        // COS (`generation` stays unchanged), so `review_sync_generation` must invalidate the cache.
        let plan = session.plan_shared_review_publish(id, &bob, None, &[], false).unwrap();
        let bob_xml = plan.xml.as_deref().expect("must emit Bob's XML").to_owned();
        let (gen_before_pull, sync_before_pull) = {
            let doc = session.get(id).unwrap();
            (doc.generation, doc.review_sync_generation)
        };
        let pull = session
            .sync_shared_review_pull(id, &[ReviewFileInput { filename: "bob.at.example.com.xml".into(), xml: bob_xml.clone(), is_mine: true }])
            .unwrap();
        assert_eq!((pull.added, pull.updated, pull.removed), (0, 0, 0));
        {
            let doc = session.get(id).unwrap();
            assert_eq!(doc.generation, gen_before_pull);
            assert_ne!(doc.review_sync_generation, sync_before_pull);
            assert!(doc.pending_review_cache.lock().unwrap().is_none());
            assert_eq!(doc.shared_review_pending(&bob), PendingChanges::default());
        }

        // Edit Bob's annotation and mark published: `generation` stays unchanged across
        // `mark_shared_review_published`, while `review_sync_generation` invalidates the cache.
        let bob_idx = session.get(id).unwrap().info.annotations[0].index;
        session.apply(id, Edit::SetAnnotationContents { page: 0, index: bob_idx, text: "Bob edited".into() }).unwrap();
        assert_eq!(session.get(id).unwrap().shared_review_pending(&bob), PendingChanges { added: 0, updated: 1, deleted: 0 });

        let plan2 = session.plan_shared_review_publish(id, &bob, Some(&bob_xml), &[], false).unwrap();
        let (gen_before_pub, sync_before_pub) = {
            let doc = session.get(id).unwrap();
            (doc.generation, doc.review_sync_generation)
        };
        session.mark_shared_review_published(id, plan2.synced_mine, plan2.mine_fingerprints).unwrap();
        {
            let doc = session.get(id).unwrap();
            assert_eq!(doc.generation, gen_before_pub);
            assert_ne!(doc.review_sync_generation, sync_before_pub);
            assert!(doc.pending_review_cache.lock().unwrap().is_none());
            assert_eq!(doc.shared_review_pending(&bob), PendingChanges::default());
        }

        // Reverting resets `shared_review_sync`, bumps `review_sync_generation`, and clears cache.
        let sync_before_revert = session.get(id).unwrap().review_sync_generation;
        session.revert(id).unwrap();
        let reverted = session.get(id).unwrap();
        assert_ne!(reverted.review_sync_generation, sync_before_revert);
        assert!(reverted.pending_review_cache.lock().unwrap().is_none());
        assert_eq!(reverted.shared_review_pending(&bob), PendingChanges::default());
    }

    #[test]
    fn commit_shared_review_pull_rejects_stale_generation_and_commits_fresh_snapshot() {
        let mut session = Session::new().with_clock(|| 1_797_589_800);
        let bytes = Arc::new(shared_review_pdf("smb://fileserver.local/reviews/.adobe/spec__rev-engine-1/"));
        let id = session.open("spec_review.pdf", None, bytes, None).unwrap();

        let alice_xml = r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments by alice@example.com</title>
<item><guid>0-alice-race</guid><author>Alice (alice@example.com)</author><description>Race test</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:text color="#ffd100" name="alice-race" page="0" rect="100,600,124,624" subject="Sticky Note" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item></channel></rss>"##;
        let files = [ReviewFileInput { filename: "alice.at.example.com.xml".into(), xml: alice_xml.into(), is_mine: false }];

        let (cos1, tracker1, gen1) = session.get(id).unwrap().shared_review_pull_snapshot().unwrap();
        let prepared_stale = prepare_shared_review_pull(cos1, tracker1, &files, gen1).unwrap();

        // Simulate a local edit landing while the worker prepared the pull.
        let hl = Shape::TextMarkup { kind: Markup::Highlight, quads: vec![[50.0, 610.0, 120.0, 610.0, 50.0, 600.0, 120.0, 600.0]] };
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 0,
                    style: Style::default_for(&hl),
                    shape: hl,
                    contents: "Local concurrent edit".into(),
                    author: "Bob".into(),
                }),
            )
            .unwrap();

        assert!(session.commit_shared_review_pull(id, prepared_stale).unwrap().is_none(), "stale prepared pull must return Ok(None)");

        // Re-preparing against the fresh snapshot preserves both the local edit and Alice's comment.
        let (cos2, tracker2, gen2) = session.get(id).unwrap().shared_review_pull_snapshot().unwrap();
        assert_ne!(gen2, gen1);
        let prepared_fresh = prepare_shared_review_pull(cos2, tracker2, &files, gen2).unwrap();
        let report = session.commit_shared_review_pull(id, prepared_fresh).unwrap().expect("fresh prepared pull must commit");
        assert_eq!(report.added, 1);
        let doc = session.get(id).unwrap();
        assert_eq!(doc.info.annotations.len(), 2);
        assert!(doc.info.annotations.iter().any(|a| a.name.as_deref() == Some("alice-race")));
        assert!(doc.info.annotations.iter().any(|a| a.contents.as_deref() == Some("Local concurrent edit")));
    }
}
