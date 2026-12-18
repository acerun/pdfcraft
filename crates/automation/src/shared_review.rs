//! Shared review (shared folder / network share RSS 2.0 + XFDF) automation tools.
//!
//! Every filesystem read and write goes through `Automation::resolve`, honoring both `--root` and
//! `AutomationRoots` (`--automation-read-root` / `--automation-write-root`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::Metadata;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use pdfcraft_engine::DocId;
use pdfcraft_engine::shared_review::{
    ReviewCommentItem, ReviewFileInput, ReviewMode, ReviewThread, ReviewerIdentity, SharedReviewMetadata, build_comment_threads,
    email_to_xml_filename, parse_review_xml,
};
use pdfcraft_render::{PageInfo, PageText};
use serde_json::{Value, json};

use crate::{Args, Automation, Result, ToolError, comments, failed, write_atomic};

/// Maximum size of a single reviewer XML file read from a shared review folder (16 MiB).
const MAX_REVIEW_XML_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum number of directory entries scanned in a shared review folder.
const MAX_REVIEW_FILES: usize = 1024;

struct ReviewFileEntry {
    input: ReviewFileInput,
    raw_bytes: Vec<u8>,
}

struct CommentFilters {
    page: Option<usize>,
    label_pages: Option<HashSet<usize>>,
    author: Option<String>,
    query: Option<String>,
    mine: bool,
    include_anchored_text: bool,
}

impl Automation {
    fn opt_doc_id(&self, a: &Args) -> Result<Option<DocId>> {
        if a.get("doc").is_some() {
            return Ok(Some(self.doc(a)?.id));
        }
        match self.session.docs() {
            [doc] => Ok(Some(doc.id)),
            _ => Ok(None),
        }
    }

    fn require_doc_id(&self, a: &Args) -> Result<DocId> {
        if a.get("doc").is_some() {
            return Ok(self.doc(a)?.id);
        }
        match self.session.docs() {
            [doc] => Ok(doc.id),
            [] => Err(failed("no open document; open a PDF with doc_open first")),
            _ => Err(failed("multiple documents are open; pass doc from doc_list")),
        }
    }

    /// Resolve `dir` and read every regular `*.xml` reviewer file inside it (skipping dotfiles and
    /// links), resolving each discovered file through `self.resolve` before opening it.
    fn read_review_dir(&self, dir: &str, email: Option<&str>) -> Result<(PathBuf, Vec<ReviewFileEntry>)> {
        let resolved_dir = self.resolve(dir, false)?;
        let my_filename = email.and_then(|e| email_to_xml_filename(e).ok());
        let mut discovered: Vec<(String, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&resolved_dir).map_err(|e| failed(format!("{dir}: {e}")))? {
            if discovered.len() >= MAX_REVIEW_FILES {
                return Err(failed(format!("shared review folder exceeds {MAX_REVIEW_FILES} XML files")));
            }
            let entry = entry.map_err(|e| failed(format!("{dir}: {e}")))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if !is_review_xml_name(&name) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = path.symlink_metadata() else { continue };
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                continue;
            }
            discovered.push((name, path));
        }
        discovered.sort_by(|a, b| a.0.cmp(&b.0));

        let mut files = Vec::with_capacity(discovered.len());
        for (filename, entry_path) in discovered {
            let resolved_file = self.resolve(&entry_path.to_string_lossy(), false)?;
            let file = std::fs::File::open(&resolved_file).map_err(|e| failed(format!("{}: {e}", resolved_file.display())))?;
            if file.metadata().is_ok_and(|m| m.is_file() && m.len() > MAX_REVIEW_XML_BYTES) {
                return Err(failed(format!("{filename}: shared review XML exceeds 16 MiB")));
            }
            let (xml, raw_bytes) = read_capped_xml(file, &filename)?;
            let is_mine = my_filename.as_ref().is_some_and(|mine| filename.eq_ignore_ascii_case(mine));
            files.push(ReviewFileEntry { input: ReviewFileInput { filename, xml, is_mine }, raw_bytes });
        }
        Ok((resolved_dir, files))
    }

    pub(crate) fn shared_review_info(&self, a: &Args) -> Result<Value> {
        let id = self.require_doc_id(a)?;
        let folder_override = a.opt_str("folder")?;
        if let Some(folder) = folder_override {
            let _ = self.resolve(folder, false)?;
        }
        let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
        let meta = doc.shared_review();
        let sync = doc.shared_review_sync();
        let page_labels = page_label_ranges(&doc.info.pages);
        let effective_dir = folder_override.or_else(|| meta.map(|m| m.server_dir.as_str()).filter(|s| !s.is_empty()));

        let (server_accessible, server_error, reviewers) = match effective_dir {
            Some(dir) => match self.read_review_dir(dir, None) {
                Ok((_, entries)) => {
                    let list: Vec<Value> = entries
                        .iter()
                        .map(|entry| match parse_review_xml(&entry.input.xml, &entry.input.filename, false) {
                            Ok(parsed) => json!({ "file": entry.input.filename, "items": parsed.items.len() }),
                            Err(err) => json!({ "file": entry.input.filename, "items": 0, "error": err.to_string() }),
                        })
                        .collect();
                    (true, None, list)
                }
                Err(err) => (false, Some(err.to_string()), Vec::new()),
            },
            None => (false, None, Vec::new()),
        };

        let mut out = json!({
            "mode": meta.map_or("local", |m| m.mode.as_str()),
            "review_id": meta.map_or("", |m| m.review_id.as_str()),
            "initiator": meta.map_or("", |m| m.initiator.as_str()),
            "source_uri": meta.map_or("", |m| m.source_uri.as_str()),
            "driver": meta.map_or("", |m| m.driver.as_str()),
            "version_info": meta.map_or("", |m| m.version_info.as_str()),
            "server_dir": effective_dir.unwrap_or(""),
            "server_accessible": server_accessible,
            "reviewers": reviewers,
            "page_labels": page_labels,
            "sync_state": {
                "synced_once": sync.synced_once,
                "remote_others": sync.remote_others.len(),
                "remote_mine": sync.remote_mine.len(),
                "last_sync_count": sync.last_sync_count,
                "last_reviewer_count": sync.last_reviewer_count,
            },
        });
        if let Some(err) = server_error {
            out["server_error"] = json!(err);
        }
        Ok(out)
    }

    pub(crate) fn shared_review_sync(&mut self, a: &Args) -> Result<Value> {
        let id = self.require_doc_id(a)?;
        let folder_override = a.opt_str("folder")?;
        let email = parse_optional_email(a)?;
        let (mode, dir) = {
            let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
            let meta = doc.shared_review();
            let dir = match folder_override {
                Some(f) => f.to_owned(),
                None => meta
                    .map(|m| m.server_dir.clone())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| failed("this document has no shared review folder; pass `folder` explicitly"))?,
            };
            let mode = meta.map_or(if folder_override.is_some() { "shared_folder" } else { "local" }, |m| m.mode.as_str());
            (mode, dir)
        };

        let (_, entries) = self.read_review_dir(&dir, email)?;
        let files: Vec<ReviewFileInput> = entries.into_iter().map(|e| e.input).collect();
        let report = self.session.sync_shared_review_pull(id, &files).map_err(failed)?;
        if report.added + report.updated + report.removed > 0 {
            self.renderers.remove(&id);
        }
        Ok(json!({
            "mode": mode,
            "server_dir": dir,
            "reviewers": report.reviewers,
            "total_server_items": report.total_server_items,
            "added": report.added,
            "updated": report.updated,
            "removed": report.removed,
            "unchanged": report.unchanged,
            "warnings": report.warnings,
        }))
    }

    pub(crate) fn shared_review_comments(&mut self, a: &Args) -> Result<Value> {
        let doc_id = self.opt_doc_id(a)?;
        let folder_override = a.opt_str("folder")?;
        let email = parse_optional_email(a)?;
        let filters = self.parse_comment_filters(a, doc_id, email)?;
        let dir = self.resolve_comments_dir(doc_id, folder_override)?;
        let (_, entries) = self.read_review_dir(&dir, email)?;

        let mut all_items: Vec<ReviewCommentItem> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        for entry in &entries {
            match parse_review_xml(&entry.input.xml, &entry.input.filename, entry.input.is_mine) {
                Ok(parsed) => all_items.extend(parsed.items),
                Err(err) => warnings.push(format!("{}: {err}", entry.input.filename)),
            }
        }
        let total_items = all_items.len();
        let threads = build_comment_threads(&all_items);

        let page_infos: Vec<PageInfo> = doc_id.and_then(|id| self.session.get(id)).map(|d| d.info.pages.clone()).unwrap_or_default();
        let anchored_texts = if filters.include_anchored_text {
            let id = doc_id.ok_or_else(|| failed("include_anchored_text requires an open document"))?;
            self.extract_thread_anchors(id, &page_infos, &threads)?
        } else {
            Vec::new()
        };

        let mut filtered: Vec<Value> = Vec::new();
        for (idx, thread) in threads.iter().enumerate() {
            let anchored = anchored_texts.get(idx).map(String::as_str);
            if !thread_matches_filters(thread, anchored, &filters) {
                continue;
            }
            filtered.push(thread_to_json(thread, &page_infos, anchored));
        }

        let mut out = json!({
            "count": filtered.len(),
            "total_items": total_items,
            "threads": filtered,
        });
        if !warnings.is_empty() {
            out["warnings"] = json!(warnings);
        }
        Ok(out)
    }

    pub(crate) fn shared_review_publish(&mut self, a: &Args) -> Result<Value> {
        let id = self.require_doc_id(a)?;
        let folder_override = a.opt_str("folder")?;
        let backup_dir_arg = a.opt_str("backup_dir")?;
        if let Some(folder) = folder_override {
            let _ = self.resolve(folder, false)?;
            let _ = self.resolve(folder, true)?;
        }
        let resolved_backup_dir = backup_dir_arg.map(|b| self.resolve(b, true)).transpose()?;

        let identity = parse_reviewer_identity(a)?;
        let xml_filename = identity.xml_filename().map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let dry_run = a.opt_bool("dry_run")?.unwrap_or(false);
        let force_delete = a.opt_bool("force_delete")?.unwrap_or(false);
        let meta = self.publish_metadata(id, folder_override)?;

        let (resolved_dir, entries) = self.read_review_dir(&meta.server_dir, Some(&identity.email))?;
        let target_candidate = resolved_dir.join(&xml_filename);
        let target_path = self.resolve(&target_candidate.to_string_lossy(), true)?;
        if !target_path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(&xml_filename)) {
            return Err(failed(format!("refusing to write outside reviewer file {xml_filename}")));
        }
        if target_path.symlink_metadata().is_ok_and(|m| is_symlink_or_reparse(&m)) {
            return Err(failed(format!("refusing to overwrite symbolic link: {}", target_path.display())));
        }

        let backup_target = match resolved_backup_dir {
            Some(bdir) => {
                if bdir.is_file() {
                    return Err(failed(format!("backup_dir is a file, not a folder: {}", bdir.display())));
                }
                let ts = self.session.current_review_time().0;
                let backup_name = format!("{xml_filename}.{ts}.bak");
                Some(self.resolve(&bdir.join(backup_name).to_string_lossy(), true)?)
            }
            None => None,
        };

        let mut existing_my_xml: Option<String> = None;
        let mut existing_my_bytes: Option<Vec<u8>> = None;
        let mut other_xmls: Vec<(String, String)> = Vec::new();
        for entry in entries {
            if entry.input.filename.eq_ignore_ascii_case(&xml_filename) {
                existing_my_xml = Some(entry.input.xml);
                existing_my_bytes = Some(entry.raw_bytes);
            } else {
                other_xmls.push((entry.input.filename, entry.input.xml));
            }
        }

        let plan = self
            .session
            .plan_shared_review_publish_with(id, &meta, &identity, existing_my_xml.as_deref(), &other_xmls, force_delete)
            .map_err(failed)?;
        if !plan.target_filename.eq_ignore_ascii_case(&xml_filename) {
            return Err(failed("publish target filename mismatch; refusing to write"));
        }

        let mut wrote = false;
        let mut backup_path: Option<String> = None;
        if !dry_run && let Some(xml) = &plan.xml {
            if let (Some(bpath), Some(old_bytes)) = (&backup_target, &existing_my_bytes) {
                write_atomic(bpath, old_bytes)?;
                backup_path = Some(bpath.to_string_lossy().into_owned());
            }
            if write_atomic(&target_path, xml.as_bytes()).is_err() {
                // Some restricted SMB shares forbid atomic rename over an existing file; fall back
                // to writing the resolved reviewer file directly.
                std::fs::write(&target_path, xml.as_bytes()).map_err(|e| failed(format!("{}: {e}", target_path.display())))?;
            }
            self.session.mark_shared_review_published(id, plan.synced_mine, plan.mine_fingerprints).map_err(failed)?;
            wrote = true;
        }

        let blocked: Vec<Value> = plan
            .blocked_deletes
            .iter()
            .map(|w| {
                json!({
                    "target_uuid": w.target_uuid,
                    "reply_uuid": w.reply_uuid,
                    "reply_author": w.reply_author,
                    "reply_content": w.reply_content,
                })
            })
            .collect();

        Ok(json!({
            "mode": meta.mode.as_str(),
            "dry_run": dry_run,
            "wrote": wrote,
            "server_xml": target_path.to_string_lossy(),
            "backup_path": backup_path,
            "added": plan.added,
            "updated": plan.updated,
            "deleted": plan.deleted,
            "unchanged": plan.unchanged,
            "blocked_deletes": blocked,
        }))
    }

    fn publish_metadata(&self, id: DocId, folder_override: Option<&str>) -> Result<SharedReviewMetadata> {
        let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
        let mut meta = match doc.shared_review() {
            Some(existing) => existing.clone(),
            None => match folder_override {
                Some(folder) => SharedReviewMetadata {
                    mode: ReviewMode::SharedFolder,
                    review_id: String::new(),
                    initiator: String::new(),
                    source_uri: String::new(),
                    driver: String::new(),
                    version_info: "26".to_owned(),
                    server_dir: folder.to_owned(),
                },
                None => return Err(failed("this document is not a shared review; pass `folder` explicitly")),
            },
        };
        if let Some(folder) = folder_override {
            meta.server_dir = folder.to_owned();
        }
        if meta.server_dir.is_empty() {
            return Err(failed("this document has no shared review folder; pass `folder` explicitly"));
        }
        Ok(meta)
    }

    fn resolve_comments_dir(&self, doc_id: Option<DocId>, folder_override: Option<&str>) -> Result<String> {
        if let Some(folder) = folder_override {
            return Ok(folder.to_owned());
        }
        let id = doc_id.ok_or_else(|| failed("no shared review folder available; pass `folder` or open a shared review PDF"))?;
        let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
        doc.shared_review()
            .map(|m| m.server_dir.clone())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| failed("this document has no shared review folder; pass `folder` explicitly"))
    }

    fn parse_comment_filters(&self, a: &Args, doc_id: Option<DocId>, email: Option<&str>) -> Result<CommentFilters> {
        let mine = a.opt_bool("mine")?.unwrap_or(false);
        if mine && email.is_none() {
            return Err(ToolError::InvalidArgs("`mine: true` requires `email`".into()));
        }
        let include_anchored_text = a.opt_bool("include_anchored_text")?.unwrap_or(false);
        if include_anchored_text {
            let id = doc_id.ok_or_else(|| failed("include_anchored_text requires an open document"))?;
            let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
            doc.check_copying().map_err(failed)?;
        }
        let page = match a.opt_int("page")? {
            None => None,
            Some(p) if p >= 1 => Some(usize::try_from(p - 1).map_err(|_| ToolError::InvalidArgs("page is out of range".into()))?),
            Some(p) => return Err(ToolError::InvalidArgs(format!("page must be at least 1 (got {p})"))),
        };
        let label_pages = match a.opt_str("page_label")? {
            None => None,
            Some(label) => {
                let id = doc_id.ok_or_else(|| failed("page_label requires an open document"))?;
                let doc = self.session.get(id).ok_or_else(|| failed("no such document"))?;
                Some(pages_matching_label(&doc.info.pages, label))
            }
        };
        let author = a.opt_str("author")?.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let query = a.opt_str("query")?.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        Ok(CommentFilters { page, label_pages, author, query, mine, include_anchored_text })
    }

    fn extract_thread_anchors(&mut self, id: DocId, page_infos: &[PageInfo], threads: &[ReviewThread]) -> Result<Vec<String>> {
        let mut needed: Vec<usize> = threads.iter().map(|t| t.root.page).filter(|&p| p < page_infos.len()).collect();
        needed.sort_unstable();
        needed.dedup();
        let texts = if needed.is_empty() { Vec::new() } else { self.page_texts(id, &needed)? };
        let by_page: HashMap<usize, Arc<PageText>> = needed.into_iter().zip(texts).collect();
        Ok(threads
            .iter()
            .map(|thread| match (by_page.get(&thread.root.page), page_infos.get(thread.root.page)) {
                (Some(text), Some(info)) => extract_anchored_text(text, info, thread),
                _ => String::new(),
            })
            .collect())
    }
}

fn parse_optional_email<'a>(a: &'a Args) -> Result<Option<&'a str>> {
    let Some(email) = a.opt_str("email")? else { return Ok(None) };
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArgs("email must be a valid email address".into()));
    }
    email_to_xml_filename(trimmed).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
    Ok(Some(trimmed))
}

fn parse_reviewer_identity(a: &Args) -> Result<ReviewerIdentity> {
    let author = a.str("author")?.trim().to_owned();
    if author.is_empty() {
        return Err(ToolError::InvalidArgs("author must not be empty".into()));
    }
    let email = a.str("email")?.trim().to_owned();
    let mut identity = ReviewerIdentity::new(author, email);
    if let Some(corp) = a.opt_str("corporation")? {
        identity.corporation = corp.trim().to_owned();
    }
    if let Some(title) = a.opt_str("title")? {
        identity.title = title.trim().to_owned();
    }
    identity.validate().map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
    Ok(identity)
}

fn is_review_xml_name(name: &str) -> bool {
    !name.starts_with('.') && name.len() > 4 && name.as_bytes().last_chunk::<4>().is_some_and(|tail| tail.eq_ignore_ascii_case(b".xml"))
}

fn is_symlink_or_reparse(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn read_capped_xml(file: impl Read, filename: &str) -> Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    file.take(MAX_REVIEW_XML_BYTES + 1).read_to_end(&mut bytes).map_err(|e| failed(format!("{filename}: {e}")))?;
    if bytes.len() as u64 > MAX_REVIEW_XML_BYTES {
        return Err(failed(format!("{filename}: shared review XML exceeds 16 MiB")));
    }
    let xml = String::from_utf8(bytes.clone()).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok((xml, bytes))
}

fn pages_matching_label(pages: &[PageInfo], label: &str) -> HashSet<usize> {
    let exact: HashSet<usize> = pages.iter().enumerate().filter(|(_, p)| p.label == label).map(|(i, _)| i).collect();
    if !exact.is_empty() {
        return exact;
    }
    let wanted = label.trim();
    pages.iter().enumerate().filter(|(_, p)| p.label.trim().eq_ignore_ascii_case(wanted)).map(|(i, _)| i).collect()
}

fn thread_matches_filters(thread: &ReviewThread, anchored: Option<&str>, f: &CommentFilters) -> bool {
    if let Some(page) = f.page
        && thread.root.page != page
    {
        return false;
    }
    if let Some(allowed) = &f.label_pages
        && !allowed.contains(&thread.root.page)
    {
        return false;
    }
    if f.mine && !thread.root.is_mine {
        return false;
    }
    if let Some(author) = &f.author
        && !thread.root.author.to_ascii_lowercase().contains(author)
    {
        return false;
    }
    if let Some(query) = &f.query {
        let in_root =
            thread.root.contents.to_ascii_lowercase().contains(query) || thread.root.subject.to_ascii_lowercase().contains(query);
        let in_anchor = anchored.is_some_and(|a| a.to_ascii_lowercase().contains(query));
        let in_replies = thread.replies.iter().any(|r| r.contents.to_ascii_lowercase().contains(query));
        if !in_root && !in_anchor && !in_replies {
            return false;
        }
    }
    true
}

fn thread_to_json(thread: &ReviewThread, page_infos: &[PageInfo], anchored: Option<&str>) -> Value {
    let root = &thread.root;
    let page_info = page_infos.get(root.page);
    let rect_json = format_item_rect(&root.rect, page_info);
    let replies: Vec<Value> = thread
        .replies
        .iter()
        .map(|r| {
            json!({
                "uuid": r.uuid,
                "author": r.author,
                "contents": r.contents,
                "created": r.created,
                "modified": r.modified,
                "in_reply_to": r.in_reply_to,
                "source_file": r.source_file,
                "is_mine": r.is_mine,
            })
        })
        .collect();
    let status_history: Vec<Value> = thread
        .status_history
        .iter()
        .map(|s| {
            json!({
                "uuid": s.uuid,
                "state": s.state,
                "author": s.author,
                "modified": s.modified,
                "source_file": s.source_file,
            })
        })
        .collect();
    let group_items: Vec<Value> = thread
        .group_items
        .iter()
        .map(|g| {
            json!({
                "uuid": g.uuid,
                "type": g.tag,
                "contents": g.contents,
                "source_file": g.source_file,
            })
        })
        .collect();
    let mut out = json!({
        "uuid": root.uuid,
        "page": root.page + 1,
        "page_label": page_info.map(|p| p.label.as_str()),
        "type": root.tag,
        "intent": root.intent,
        "author": root.author,
        "subject": root.subject,
        "contents": root.contents,
        "color": root.color,
        "created": root.created,
        "modified": root.modified,
        "rect": rect_json,
        "source_file": root.source_file,
        "is_mine": root.is_mine,
        "review_status": thread.review_status,
        "status_history": status_history,
        "replies": replies,
        "group_items": group_items,
    });
    if let Some(text) = anchored {
        out["anchored_text"] = json!(text);
    }
    out
}

fn format_item_rect(rect: &[f64], page_info: Option<&PageInfo>) -> Value {
    if rect.len() == 4
        && rect.iter().all(|v| v.is_finite())
        && let Some(info) = page_info
    {
        let view = comments::rect_to_view(info, [rect[0] as f32, rect[1] as f32, rect[2] as f32, rect[3] as f32]);
        return json!(view);
    }
    json!(rect)
}

fn parse_csv_f64(raw: &str) -> Vec<f64> {
    raw.split(',').filter_map(|s| s.trim().parse::<f64>().ok().filter(|v| v.is_finite())).collect()
}

fn extract_anchored_text(page_text: &PageText, page_info: &PageInfo, thread: &ReviewThread) -> String {
    let coords_src = if !thread.root.coords.trim().is_empty() {
        Some(thread.root.coords.as_str())
    } else {
        thread.group_items.iter().find(|g| !g.coords.trim().is_empty()).map(|g| g.coords.as_str())
    };
    if let Some(coords) = coords_src {
        let nums = parse_csv_f64(coords);
        if nums.len() >= 8 {
            let mut glyphs = BTreeSet::new();
            for quad in nums.as_chunks::<8>().0 {
                let xs = [quad[0], quad[2], quad[4], quad[6]];
                let ys = [quad[1], quad[3], quad[5], quad[7]];
                let x0 = xs.into_iter().fold(f64::INFINITY, f64::min) as f32;
                let x1 = xs.into_iter().fold(f64::NEG_INFINITY, f64::max) as f32;
                let y0 = ys.into_iter().fold(f64::INFINITY, f64::min) as f32;
                let y1 = ys.into_iter().fold(f64::NEG_INFINITY, f64::max) as f32;
                let view = comments::rect_to_view(page_info, [x0, y0, x1, y1]);
                let padded = [view[0] - 0.5, view[1] - 0.5, view[2] + 0.5, view[3] + 0.5];
                glyphs.extend(page_text.glyphs_in(padded));
            }
            if !glyphs.is_empty() {
                let ordered: Vec<usize> = glyphs.into_iter().collect();
                return page_text.column_text(&ordered).trim().to_owned();
            }
        }
    }

    let rect_src = if thread.root.rect.len() == 4 {
        Some(thread.root.rect.as_slice())
    } else {
        thread.group_items.iter().find(|g| g.rect.len() == 4).map(|g| g.rect.as_slice())
    };
    if let Some(r) = rect_src
        && r.iter().all(|v| v.is_finite())
    {
        let view = comments::rect_to_view(page_info, [r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32]);
        let padded = [view[0] - 0.5, view[1] - 0.5, view[2] + 0.5, view[3] + 0.5];
        let glyphs = page_text.glyphs_in(padded);
        if !glyphs.is_empty() {
            return page_text.column_text(&glyphs).trim().to_owned();
        }
    }
    String::new()
}

fn page_label_ranges(pages: &[PageInfo]) -> Vec<Value> {
    let mut ranges: Vec<(usize, usize, &str, &str)> = Vec::new();
    for (idx, p) in pages.iter().enumerate() {
        let phys = idx + 1;
        let label = p.label.as_str();
        if let Some(last) = ranges.last_mut()
            && is_next_page_label(last.3, label)
        {
            last.1 = phys;
            last.3 = label;
        } else {
            ranges.push((phys, phys, label, label));
        }
    }
    ranges
        .into_iter()
        .map(|(ps, pe, ls, le)| json!({ "physical_start": ps, "physical_end": pe, "label_start": ls, "label_end": le }))
        .collect()
}

fn is_next_page_label(prev: &str, next: &str) -> bool {
    let (p_pre, p_num) = split_trailing_digits(prev);
    let (n_pre, n_num) = split_trailing_digits(next);
    if !p_num.is_empty()
        && !n_num.is_empty()
        && p_pre == n_pre
        && let (Ok(a), Ok(b)) = (p_num.parse::<u64>(), n_num.parse::<u64>())
        && a.checked_add(1) == Some(b)
    {
        return true;
    }
    for upper in [false, true] {
        if let (Some(a), Some(b)) = (parse_roman(prev, upper), parse_roman(next, upper))
            && a.checked_add(1) == Some(b)
        {
            return true;
        }
    }
    for upper in [false, true] {
        if let (Some(a), Some(b)) = (parse_pdf_alpha(prev, upper), parse_pdf_alpha(next, upper))
            && a.checked_add(1) == Some(b)
        {
            return true;
        }
    }
    false
}

fn split_trailing_digits(s: &str) -> (&str, &str) {
    let cut = s.bytes().rposition(|b| !b.is_ascii_digit()).map_or(0, |i| i + 1);
    s.split_at(cut)
}

fn parse_roman(s: &str, upper: bool) -> Option<u32> {
    if s.is_empty() || s.len() > 16 {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        let c = if upper {
            b.is_ascii_uppercase().then_some(b)?
        } else {
            b.is_ascii_lowercase().then_some(b.to_ascii_uppercase())?
        };
        match c {
            b'I' => Some(1),
            b'V' => Some(5),
            b'X' => Some(10),
            b'L' => Some(50),
            b'C' => Some(100),
            b'D' => Some(500),
            b'M' => Some(1000),
            _ => None,
        }
    };
    let mut total = 0u32;
    let mut prev = 0u32;
    for &b in s.as_bytes().iter().rev() {
        let v = val(b)?;
        if v < prev {
            total = total.checked_sub(v)?;
        } else {
            total = total.checked_add(v)?;
            prev = v;
        }
    }
    (total > 0).then_some(total)
}

fn parse_pdf_alpha(s: &str, upper: bool) -> Option<u32> {
    let bytes = s.as_bytes();
    let &first = bytes.first()?;
    let valid = if upper { first.is_ascii_uppercase() } else { first.is_ascii_lowercase() };
    if !valid || !bytes.iter().all(|&b| b == first) {
        return None;
    }
    let base = if upper { b'A' } else { b'a' };
    let repeat = u32::try_from(bytes.len()).ok()?;
    let letter = u32::from(first - base) + 1;
    repeat.checked_sub(1)?.checked_mul(26)?.checked_add(letter)
}
