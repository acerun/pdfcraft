//! End-to-end tests for Shared Review tools (`shared_review_info`, `shared_review_sync`,
//! `shared_review_comments`, `shared_review_publish`), `comment_add` text-anchoring enhancements
//! (`page_label`, `context_before`, `context_after`, `occurrence`), and root confinement.

use std::path::{Path, PathBuf};

use pdfcraft_automation::file_access::AutomationRoots;
use pdfcraft_automation::{Automation, Content, ToolError};
use pdfcraft_cos::{Dict, Document, Object, PdfString, SaveOptions, Stream, write_full};
use serde_json::{Value, json};

#[track_caller]
fn workdir(tag: &str) -> PathBuf {
    let caller = std::panic::Location::caller();
    let dir = std::env::temp_dir().join(format!(
        "pdfcraft-shared-review-{tag}-{}-{}-{}",
        std::process::id(),
        caller.line(),
        caller.column()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ok(a: &mut Automation, tool: &str, args: Value) -> Value {
    match a.call(tool, &args).map(|mut c| c.remove(0)) {
        Ok(Content::Json(v)) => v,
        other => panic!("{tool} {args}: {other:?}"),
    }
}

fn err(a: &mut Automation, tool: &str, args: Value) -> ToolError {
    a.call(tool, &args).expect_err(&format!("{tool} {args} should fail"))
}

fn path_to_file_uri(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let plain = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let slash = plain.replace('\\', "/").replace(' ', "%20");
    if slash.starts_with('/') { format!("file://{slash}/") } else { format!("file:///{slash}/") }
}

/// Build a multi-page PDF with specified lines of text per page and optional `Collab.registerReview`
/// script metadata pointing at `source_uri`.
fn build_review_pdf(pages_lines: &[&[&str]], source_uri: Option<&str>) -> Vec<u8> {
    let mut cos = Document::new_empty();
    let root = cos.root().unwrap();
    let pages_ref = cos.get(root).as_dict().unwrap().reference(b"Pages").unwrap();

    let mut font = Dict::new();
    font.set(b"Type".to_vec(), Object::name("Font"));
    font.set(b"Subtype".to_vec(), Object::name("Type1"));
    font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
    let font_ref = cos.add(font);

    let mut font_map = Dict::new();
    font_map.set(b"F1".to_vec(), Object::Ref(font_ref));
    let mut resources = Dict::new();
    resources.set(b"Font".to_vec(), Object::Dict(font_map));

    let mut kids = Vec::with_capacity(pages_lines.len());
    for lines in pages_lines {
        let mut content = String::new();
        for (i, line) in lines.iter().enumerate() {
            let y = 700 - (i as i32) * 40;
            let escaped = line.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
            content.push_str(&format!("BT /F1 12 Tf 50 {y} Td ({escaped}) Tj ET\n"));
        }
        let raw = content.into_bytes();
        let mut sdict = Dict::new();
        sdict.set(b"Length".to_vec(), Object::Int(raw.len() as i64));
        let stream_ref = cos.add(Object::Stream(Stream { dict: sdict, raw: raw.into() }));

        let mut page = Dict::new();
        page.set(b"Type".to_vec(), Object::name("Page"));
        page.set(b"Parent".to_vec(), Object::Ref(pages_ref));
        page.set(b"MediaBox".to_vec(), Object::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]));
        page.set(b"Resources".to_vec(), Object::Dict(resources.clone()));
        page.set(b"Contents".to_vec(), Object::Ref(stream_ref));
        kids.push(Object::Ref(cos.add(page)));
    }
    cos.update_dict(pages_ref, |d| {
        d.set(b"Count".to_vec(), Object::Int(kids.len() as i64));
        d.set(b"Kids".to_vec(), Object::Array(kids));
    })
    .unwrap();

    if let Some(uri) = source_uri {
        let js = format!(
            r#"Collab.registerReview({{
                id: (new String("rev-auto-1")),
                initiator: (new String("lead@example.com")),
                source: (new String("{uri}")),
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
    }

    write_full(&cos, &SaveOptions::default()).unwrap()
}

fn sample_alice_xml(include_alice_2: bool, include_reply_to_bob: bool) -> String {
    let note_item = if include_alice_2 {
        r##"<item><title>Note by Alice (alice@example.com)</title>
<guid>1-alice-2</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Verify voltage rail&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:05:00 +08:00</pubDate>
<m:text color="#ff6600" creationdate="D:20261218100500+08'00'" date="D:20261218100500+08'00'" flags="print,nozoom,norotate" name="alice-2" page="1" rect="50,680,74,704" subject="Power" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item>"##
    } else {
        ""
    };
    let reply_item = if include_reply_to_bob {
        r##"<item><title>Reply by Alice (alice@example.com)</title>
<guid>0-alice-reply-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Agreed with Bob&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:15:00 +08:00</pubDate>
<m:text color="#ffd100" creationdate="D:20261218101500+08'00'" date="D:20261218101500+08'00'" flags="print,nozoom,norotate" inreplyto="bob-existing-1" name="alice-reply-1" page="0" rect="50,650,74,674" reftype="R" subject="Sticky Note" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item>"##
    } else {
        ""
    };
    format!(
        r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments on spec_review.pdf by alice@example.com</title>
<lastBuildDate>Fri, 18 Dec 2026 10:15:00 +08:00</lastBuildDate>
<item><title>Highlight Annotation by Alice (alice@example.com)</title>
<guid>0-alice-1</guid><author>Alice (alice@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Check clock tolerance&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:00:00 +08:00</pubDate>
<m:highlight color="#ffd100" coords="50,714,320,714,50,696,320,696" creationdate="D:20261218100000+08'00'" date="D:20261218100000+08'00'" flags="print" intent="Highlight" name="alice-1" opacity="0.4" page="0" rect="50,696,320,714" subject="Timing" title="Alice (alice@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"><m:popup rect="612,596,816,714"/></m:highlight>
</item>
{note_item}
{reply_item}
</channel></rss>
"##
    )
}

fn sample_bob_xml() -> String {
    r##"<?xml version="1.0"?>
<rss version="2.0"><channel><title>Comments on spec_review.pdf by bob@example.com</title>
<link>acrobat:Review?reviewID=rev-auto-1</link>
<ttl>60</ttl>
<lastBuildDate>Fri, 18 Dec 2026 10:10:00 +08:00</lastBuildDate>
<m:reviewInfo xmlns:m="http://ns.adobe.com/Acrobat/RSS/Reviews/"><m:initiator>lead@example.com</m:initiator>
<m:reviewID>rev-auto-1</m:reviewID>
<m:reviewer><m:corporation>Acme Corp</m:corporation>
<m:displayName>Bob</m:displayName>
<m:email>bob@example.com</m:email>
<m:isAdmin>false</m:isAdmin>
<m:title>Engineer</m:title>
</m:reviewer>
<m:versionInfo>26</m:versionInfo>
</m:reviewInfo>
<readcomments><readcomment guid="0-bob-existing-1"/><readcomment guid="0-bob-delete-me"/></readcomments>
<item><title>Note by Bob (bob@example.com)</title>
<guid>0-bob-existing-1</guid><author>Bob (bob@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Bob original note&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:08:00 +08:00</pubDate>
<m:text color="#0078d6" creationdate="D:20261218100800+08'00'" date="D:20261218100800+08'00'" flags="print,nozoom,norotate" name="bob-existing-1" page="0" rect="50,650,74,674" subject="Note" title="Bob (bob@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item>
<item><title>Note by Bob (bob@example.com)</title>
<guid>0-bob-delete-me</guid><author>Bob (bob@example.com)</author>
<description>&lt;?xml version=&quot;1.0&quot;?&gt;&lt;body xmlns=&quot;http://www.w3.org/1999/xhtml&quot;&gt;&lt;p&gt;&lt;span&gt;Temporary draft&lt;/span&gt;&lt;/p&gt;&lt;/body&gt;</description>
<pubDate>Fri, 18 Dec 2026 10:09:00 +08:00</pubDate>
<m:text color="#0078d6" creationdate="D:20261218100900+08'00'" date="D:20261218100900+08'00'" flags="print,nozoom,norotate" name="bob-delete-me" page="0" rect="100,650,124,674" subject="Draft" title="Bob (bob@example.com)" xmlns:m="http://ns.adobe.com/xfdf/"/>
</item>
</channel></rss>
"##
    .to_owned()
}

struct E2eReviewFixture {
    dir: PathBuf,
    backup_dir: PathBuf,
    alice_path: PathBuf,
    bob_path: PathBuf,
    alice_initial: String,
    bob_initial: String,
}

fn setup_e2e_review_fixture() -> E2eReviewFixture {
    let dir = workdir("e2e");
    let server_dir = dir.join("review_server");
    let backup_dir = dir.join("backups");
    std::fs::create_dir_all(&server_dir).unwrap();
    std::fs::create_dir_all(&backup_dir).unwrap();

    let alice_path = server_dir.join("alice.at.example.com.xml");
    let bob_path = server_dir.join("bob.at.example.com.xml");
    let alice_initial = sample_alice_xml(true, true);
    let bob_initial = sample_bob_xml();
    std::fs::write(&alice_path, &alice_initial).unwrap();
    std::fs::write(&bob_path, &bob_initial).unwrap();
    // Hidden temp files must be ignored by sync and comments listing.
    std::fs::write(server_dir.join(".alice.at.example.com.tmp.xml"), "not valid xml").unwrap();

    let pdf_path = dir.join("spec_review.pdf");
    let pdf_bytes = build_review_pdf(
        &[
            &["Primary clock is 100 MHz nominal.", "Backup clock is 100 MHz fallback."],
            &["Power rail VDD is 3.3 V steady."],
            &["Appendix A summary notes."],
        ],
        Some(&path_to_file_uri(&server_dir)),
    );
    std::fs::write(&pdf_path, pdf_bytes).unwrap();
    E2eReviewFixture { dir, backup_dir, alice_path, bob_path, alice_initial, bob_initial }
}

fn assert_e2e_info(a: &mut Automation, doc: u64) {
    let info = ok(a, "shared_review_info", json!({ "doc": doc }));
    assert_eq!(info["mode"], "shared_folder");
    assert_eq!(info["review_id"], "rev-auto-1");
    assert_eq!(info["initiator"], "lead@example.com");
    assert_eq!(info["server_accessible"], true);
    let reviewers = info["reviewers"].as_array().unwrap();
    assert_eq!(reviewers.len(), 2, "hidden dotfile must be skipped: {info}");
    assert_eq!(reviewers[0]["file"], "alice.at.example.com.xml");
    assert_eq!(reviewers[0]["items"], 3);
    assert_eq!(reviewers[1]["file"], "bob.at.example.com.xml");
    assert_eq!(reviewers[1]["items"], 2);
    assert_eq!(
        info["page_labels"],
        json!([
            { "physical_start": 1, "physical_end": 2, "label_start": "i", "label_end": "ii" },
            { "physical_start": 3, "physical_end": 3, "label_start": "1", "label_end": "1" },
        ])
    );
    assert_eq!(info["sync_state"]["synced_once"], false);
}

fn assert_e2e_comment_queries(a: &mut Automation, doc: u64) {
    let all_threads = ok(a, "shared_review_comments", json!({ "doc": doc, "email": "bob@example.com", "include_anchored_text": true }));
    assert_eq!(all_threads["total_items"], 5);
    assert_eq!(all_threads["count"], 4, "Alice's reply attaches to Bob's thread: {all_threads}");

    let by_page = ok(a, "shared_review_comments", json!({ "doc": doc, "page": 2 }));
    assert_eq!(by_page["count"], 1);
    assert_eq!(by_page["threads"][0]["uuid"], "alice-2");

    let by_label = ok(a, "shared_review_comments", json!({ "doc": doc, "page_label": "ii" }));
    assert_eq!(by_label["count"], 1);
    assert_eq!(by_label["threads"][0]["uuid"], "alice-2");

    let by_author = ok(a, "shared_review_comments", json!({ "doc": doc, "author": "alice" }));
    assert_eq!(by_author["count"], 2);

    let by_mine = ok(a, "shared_review_comments", json!({ "doc": doc, "email": "bob@example.com", "mine": true }));
    assert_eq!(by_mine["count"], 2);
    assert!(by_mine["threads"].as_array().unwrap().iter().all(|t| t["is_mine"] == true));

    // `mine: true` without `email` must be rejected.
    assert!(matches!(err(a, "shared_review_comments", json!({ "doc": doc, "mine": true })), ToolError::InvalidArgs(_)));

    // Query matching PDF anchored text (`nominal` only exists in the PDF page text, not comment body).
    let by_anchor =
        ok(a, "shared_review_comments", json!({ "doc": doc, "query": "nominal", "include_anchored_text": true }));
    assert_eq!(by_anchor["count"], 1, "{by_anchor}");
    assert_eq!(by_anchor["threads"][0]["uuid"], "alice-1");
    assert!(by_anchor["threads"][0]["anchored_text"].as_str().unwrap().contains("100 MHz nominal"), "{by_anchor}");

    // Query matching reply text.
    let by_reply = ok(a, "shared_review_comments", json!({ "doc": doc, "query": "agreed with bob" }));
    assert_eq!(by_reply["count"], 1);
    assert_eq!(by_reply["threads"][0]["uuid"], "bob-existing-1");
}

fn assert_e2e_sync_and_local_edits(a: &mut Automation, clean_doc: u64) {
    let sync = ok(a, "shared_review_sync", json!({ "doc": clean_doc, "email": "bob@example.com" }));
    assert_eq!(sync["reviewers"], 2);
    assert_eq!(sync["total_server_items"], 5);
    assert_eq!(sync["added"], 5);
    assert_eq!(sync["updated"], 0);
    assert_eq!(sync["removed"], 0);
    let clean_info = ok(a, "doc_info", json!({ "doc": clean_doc }));
    assert_eq!(clean_info["document"]["dirty"], false, "syncing into a clean PDF must keep it clean");

    // Re-syncing unchanged server files is a no-op.
    let resync = ok(a, "command_run", json!({ "id": "comment.review_check", "params": { "doc": clean_doc, "email": "bob@example.com" } }));
    assert_eq!(resync["added"], 0);
    assert_eq!(resync["updated"], 0);
    assert_eq!(resync["removed"], 0);
    assert_eq!(resync["unchanged"], 5);

    // Bob edits his note, deletes his un-replied draft, replies to Alice, and adds a highlight.
    ok(a, "comment_edit", json!({ "doc": clean_doc, "id": "bob-existing-1", "contents": "Bob updated note" }));
    ok(a, "comment_delete", json!({ "doc": clean_doc, "id": "bob-delete-me" }));
    ok(a, "comment_reply", json!({ "doc": clean_doc, "id": "alice-1", "text": "Confirmed in lab", "author": "Bob (bob@example.com)" }));
    ok(
        a,
        "comment_add",
        json!({ "doc": clean_doc, "page": 1, "type": "highlight", "find": "Backup clock", "contents": "Review fallback", "author": "Bob (bob@example.com)" }),
    );
}

fn assert_e2e_publish_and_backup(a: &mut Automation, clean_doc: u64, fx: &E2eReviewFixture) {
    let dry = ok(
        a,
        "shared_review_publish",
        json!({
            "doc": clean_doc,
            "author": "Bob",
            "email": "bob@example.com",
            "dry_run": true,
            "backup_dir": "backups"
        }),
    );
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["wrote"], false);
    assert_eq!(dry["added"].as_array().unwrap().len(), 2);
    assert_eq!(dry["updated"], json!(["bob-existing-1"]));
    assert_eq!(dry["deleted"], json!(["bob-delete-me"]));
    assert_eq!(std::fs::read_to_string(&fx.bob_path).unwrap(), fx.bob_initial, "dry_run must leave XML untouched");
    assert_eq!(std::fs::read_dir(&fx.backup_dir).unwrap().count(), 0, "dry_run must create no backup");

    let pub_res = ok(
        a,
        "shared_review_publish",
        json!({
            "doc": clean_doc,
            "author": "Bob",
            "email": "bob@example.com",
            "backup_dir": "backups"
        }),
    );
    assert_eq!(pub_res["wrote"], true);
    let backup_path = PathBuf::from(pub_res["backup_path"].as_str().unwrap());
    assert!(backup_path.is_file());
    assert_eq!(std::fs::read_to_string(&backup_path).unwrap(), fx.bob_initial, "backup must match previous Bob XML verbatim");
    assert_eq!(std::fs::read_to_string(&fx.alice_path).unwrap(), fx.alice_initial);

    let bob_after = std::fs::read_to_string(&fx.bob_path).unwrap();
    assert!(bob_after.contains("<m:corporation>Acme Corp</m:corporation>"), "must preserve reviewInfo: {bob_after}");
    assert!(bob_after.contains(r#"guid="0-bob-existing-1""#), "must preserve surviving readcomment");
    assert!(!bob_after.contains("0-bob-delete-me"), "deleted comment and its readcomment must be pruned");
    assert!(bob_after.contains("Bob updated note"));
    assert!(bob_after.contains("Confirmed in lab"));
    assert!(bob_after.contains(r#"inreplyto="alice-1""#));
    assert!(bob_after.contains("Review fallback"));
    assert!(!bob_after.contains("Check clock tolerance"), "other reviewer's comment must never enter Bob's XML");
}

fn assert_e2e_delete_guard_and_remote_removal(a: &mut Automation, clean_doc: u64, fx: &E2eReviewFixture) {
    // Cross-user reply deletion guard: Bob deletes `bob-existing-1` which Alice replied to.
    ok(a, "comment_delete", json!({ "doc": clean_doc, "id": "bob-existing-1" }));
    let blocked = ok(
        a,
        "shared_review_publish",
        json!({ "doc": clean_doc, "author": "Bob", "email": "bob@example.com" }),
    );
    assert_eq!(blocked["wrote"], false, "blocked delete with no other changes must not write");
    assert_eq!(blocked["deleted"].as_array().unwrap().len(), 0);
    assert_eq!(blocked["blocked_deletes"].as_array().unwrap().len(), 1);
    assert_eq!(blocked["blocked_deletes"][0]["target_uuid"], "bob-existing-1");
    assert_eq!(blocked["blocked_deletes"][0]["reply_uuid"], "alice-reply-1");
    assert!(std::fs::read_to_string(&fx.bob_path).unwrap().contains("Bob updated note"));

    // Forcing deletion overrides the guard and deletes `bob-existing-1` from Bob's XML only.
    let forced = ok(
        a,
        "shared_review_publish",
        json!({ "doc": clean_doc, "author": "Bob", "email": "bob@example.com", "force_delete": true }),
    );
    assert_eq!(forced["wrote"], true);
    assert_eq!(forced["deleted"], json!(["bob-existing-1"]));
    assert!(!std::fs::read_to_string(&fx.bob_path).unwrap().contains("bob-existing-1"));
    assert_eq!(std::fs::read_to_string(&fx.alice_path).unwrap(), fx.alice_initial);

    // Remote deletion in Alice's XML is reflected on next sync.
    std::fs::write(&fx.alice_path, sample_alice_xml(false, true)).unwrap();
    let after_remote_del = ok(a, "shared_review_sync", json!({ "doc": clean_doc, "email": "bob@example.com" }));
    assert_eq!(after_remote_del["removed"], 1, "Alice's removed comment must be removed from doc: {after_remote_del}");
}

#[test]
fn shared_review_info_sync_comments_and_publish_end_to_end() {
    let fx = setup_e2e_review_fixture();
    let mut a = Automation::new().with_root(&fx.dir).unwrap().with_clock(|| 1_797_600_000);
    let doc = ok(&mut a, "doc_open", json!({ "path": "spec_review.pdf" }))["doc"].as_u64().unwrap();

    // Assign Roman labels i..ii on pages 1..2 and decimal 1 on page 3.
    ok(&mut a, "page_number", json!({ "doc": doc, "from": 1, "to": 2, "style": "lower-roman", "start": 1 }));
    ok(&mut a, "page_number", json!({ "doc": doc, "from": 3, "to": 3, "style": "decimal", "start": 1 }));

    assert_e2e_info(&mut a, doc);
    assert_e2e_comment_queries(&mut a, doc);

    let clean_doc = ok(&mut a, "doc_open", json!({ "path": "spec_review.pdf" }))["doc"].as_u64().unwrap();
    assert_e2e_sync_and_local_edits(&mut a, clean_doc);
    assert_e2e_publish_and_backup(&mut a, clean_doc, &fx);
    assert_e2e_delete_guard_and_remote_removal(&mut a, clean_doc, &fx);

    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[test]
fn shared_review_info_handles_local_pdf_and_out_of_root_embedded_server() {
    let base = workdir("local-and-outside");
    let root = base.join("root");
    let outside_server = base.join("outside_server");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside_server).unwrap();
    std::fs::write(outside_server.join("alice.at.example.com.xml"), sample_alice_xml(true, false)).unwrap();

    // Local PDF without embedded shared review metadata.
    std::fs::write(root.join("local.pdf"), build_review_pdf(&[&["Hello local"]], None)).unwrap();
    // Shared review PDF whose embedded server URI points outside `--root`.
    std::fs::write(root.join("outside_ref.pdf"), build_review_pdf(&[&["Hello remote"]], Some(&path_to_file_uri(&outside_server)))).unwrap();

    let mut a = Automation::new().with_root(&root).unwrap();
    let local_doc = ok(&mut a, "doc_open", json!({ "path": "local.pdf" }))["doc"].as_u64().unwrap();
    let local_info = ok(&mut a, "shared_review_info", json!({ "doc": local_doc }));
    assert_eq!(local_info["mode"], "local");
    assert_eq!(local_info["server_accessible"], false);
    assert_eq!(local_info["reviewers"], json!([]));

    let remote_doc = ok(&mut a, "doc_open", json!({ "path": "outside_ref.pdf" }))["doc"].as_u64().unwrap();
    let remote_info = ok(&mut a, "shared_review_info", json!({ "doc": remote_doc }));
    assert_eq!(remote_info["mode"], "shared_folder");
    assert_eq!(remote_info["server_accessible"], false, "embedded path outside root must not be read");
    assert_eq!(remote_info["reviewers"], json!([]));
    assert!(remote_info["server_error"].as_str().is_some());

    // Explicit `folder` override outside `--root` must return an error.
    let refused = err(&mut a, "shared_review_info", json!({ "doc": local_doc, "folder": outside_server.to_string_lossy() }));
    assert!(refused.to_string().contains("outside"), "{refused}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn comment_add_anchors_by_page_label_context_and_occurrence() {
    let dir = workdir("comment-anchor");
    let pdf = build_review_pdf(
        &[
            &[
                "Primary clock is 100 MHz nominal.",
                "Backup clock is 100 MHz fallback.",
                "Debug clock is 100 MHz test.",
            ],
            &["Front matter section alpha."],
            &["Main body section beta."],
            &["Appendix section gamma."],
        ],
        None,
    );
    std::fs::write(dir.join("manual.pdf"), pdf).unwrap();

    let mut a = Automation::new().with_root(&dir).unwrap();
    let doc = ok(&mut a, "doc_open", json!({ "path": "manual.pdf" }))["doc"].as_u64().unwrap();

    // Label pages: p1="i", p2="ii", p3="1", p4="1" (duplicate label "1" on pages 3 and 4).
    ok(&mut a, "page_number", json!({ "doc": doc, "from": 1, "to": 2, "style": "lower-roman", "start": 1 }));
    ok(&mut a, "page_number", json!({ "doc": doc, "from": 3, "to": 3, "style": "decimal", "start": 1 }));
    ok(&mut a, "page_number", json!({ "doc": doc, "from": 4, "to": 4, "style": "decimal", "start": 1 }));

    // 1. Disambiguate repeated "100 MHz" on page 1 using occurrence, context_before, context_after.
    let h1 = ok(
        &mut a,
        "comment_add",
        json!({ "doc": doc, "page_label": "i", "type": "highlight", "find": "100 MHz", "occurrence": 1, "contents": "occ1" }),
    );
    let h2 = ok(
        &mut a,
        "comment_add",
        json!({ "doc": doc, "page": 1, "type": "highlight", "find": "100 MHz", "context_after": "fallback", "contents": "ctx_after" }),
    );
    let h3 = ok(
        &mut a,
        "comment_add",
        json!({ "doc": doc, "page": 1, "type": "highlight", "find": "100 MHz", "context_before": "Debug clock", "contents": "ctx_before" }),
    );
    assert_eq!(h1["comment"]["page"], 1);
    assert_eq!(h2["comment"]["page"], 1);
    assert_eq!(h3["comment"]["page"], 1);

    // Check vertical positions (y increases downward in view space): occ1 < ctx_after < ctx_before.
    let list = ok(&mut a, "comment_list", json!({ "doc": doc, "page": 1 }));
    let comments = list["comments"].as_array().unwrap();
    let y_of = |text: &str| -> f64 {
        comments.iter().find(|c| c["contents"] == text).unwrap()["rect"][1].as_f64().unwrap()
    };
    let (y1, y2, y3) = (y_of("occ1"), y_of("ctx_after"), y_of("ctx_before"));
    assert!(y1 < y2 && y2 < y3, "expected strictly increasing y positions: {y1}, {y2}, {y3}");

    // 2. Replace Text using page_label + context_before.
    let rep = ok(
        &mut a,
        "comment_add",
        json!({
            "doc": doc,
            "page_label": "i",
            "type": "replace",
            "find": "100 MHz",
            "context_before": "Backup clock",
            "contents": "200 MHz"
        }),
    );
    assert_eq!(rep["comment"]["page"], 1);
    assert_eq!(rep["comment"]["type"], "replace");

    // 3. Duplicate page_label "1" (pages 3 & 4) is disambiguated by `find`.
    let dup_ok = ok(
        &mut a,
        "comment_add",
        json!({ "doc": doc, "page_label": "1", "type": "underline", "find": "gamma", "contents": "In appendix" }),
    );
    assert_eq!(dup_ok["comment"]["page"], 4);

    // Duplicate page_label without `find` is rejected cleanly.
    assert!(matches!(
        err(&mut a, "comment_add", json!({ "doc": doc, "page_label": "1", "type": "note", "at": [20, 20], "contents": "ambiguous" })),
        ToolError::InvalidArgs(_)
    ));

    // Error cases: missing page & page_label, both given, unmatched context, out-of-range occurrence.
    assert!(matches!(
        err(&mut a, "comment_add", json!({ "doc": doc, "type": "note", "at": [20, 20] })),
        ToolError::InvalidArgs(_)
    ));
    assert!(matches!(
        err(&mut a, "comment_add", json!({ "doc": doc, "page": 1, "page_label": "i", "type": "note", "at": [20, 20] })),
        ToolError::InvalidArgs(_)
    ));
    assert!(matches!(
        err(&mut a, "comment_add", json!({ "doc": doc, "page": 1, "type": "highlight", "find": "100 MHz", "context_before": "nonexistent" })),
        ToolError::Failed(_)
    ));
    assert!(matches!(
        err(&mut a, "comment_add", json!({ "doc": doc, "page": 1, "type": "highlight", "find": "100 MHz", "occurrence": 9 })),
        ToolError::Failed(_)
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shared_review_tools_enforce_automation_roots_confinement() {
    let base = workdir("roots");
    let read_dir = base.join("read");
    let write_dir = base.join("write");
    let shared_dir = base.join("shared");
    let outside_dir = base.join("outside");
    for d in [&read_dir, &write_dir, &shared_dir, &outside_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let pdf_bytes = build_review_pdf(&[&["Confinement test text"]], None);
    std::fs::write(read_dir.join("doc.pdf"), &pdf_bytes).unwrap();
    std::fs::write(shared_dir.join("doc.pdf"), &pdf_bytes).unwrap();
    std::fs::write(read_dir.join("alice.at.example.com.xml"), sample_alice_xml(true, false)).unwrap();
    std::fs::write(shared_dir.join("alice.at.example.com.xml"), sample_alice_xml(true, false)).unwrap();
    std::fs::write(outside_dir.join("alice.at.example.com.xml"), sample_alice_xml(true, false)).unwrap();

    // Disjoint read and write roots.
    let roots = AutomationRoots::new(Some(&read_dir), Some(&write_dir)).unwrap();
    let mut a = Automation::new().with_automation_roots(roots).with_clock(|| 1_797_600_000);
    let doc = ok(&mut a, "doc_open", json!({ "path": read_dir.join("doc.pdf").to_string_lossy() }))["doc"].as_u64().unwrap();

    // Reads outside read_root are refused.
    for tool in ["shared_review_info", "shared_review_sync", "shared_review_comments"] {
        let e = err(&mut a, tool, json!({ "doc": doc, "folder": outside_dir.to_string_lossy() }));
        assert!(e.to_string().contains("outside the read root"), "{tool}: {e}");
        let e = err(&mut a, tool, json!({ "doc": doc, "folder": write_dir.to_string_lossy() }));
        assert!(e.to_string().contains("outside the read root"), "{tool}: {e}");
    }

    // Publish to read_dir (not writable) or outside_dir is refused.
    let e = err(
        &mut a,
        "shared_review_publish",
        json!({ "doc": doc, "author": "Bob", "email": "bob@example.com", "folder": read_dir.to_string_lossy() }),
    );
    assert!(e.to_string().contains("outside the write root"), "{e}");

    let e = err(
        &mut a,
        "shared_review_publish",
        json!({ "doc": doc, "author": "Bob", "email": "bob@example.com", "folder": outside_dir.to_string_lossy(), "dry_run": true }),
    );
    assert!(e.to_string().contains("outside the read root") || e.to_string().contains("outside the write root"), "{e}");

    // Same root for both read and write allows full sync + publish, while backup_dir outside write root is still refused.
    let both = AutomationRoots::new(Some(&shared_dir), Some(&shared_dir)).unwrap();
    let mut b = Automation::new().with_automation_roots(both).with_clock(|| 1_797_600_000);
    let doc_b = ok(&mut b, "doc_open", json!({ "path": shared_dir.join("doc.pdf").to_string_lossy() }))["doc"].as_u64().unwrap();
    ok(&mut b, "shared_review_sync", json!({ "doc": doc_b, "folder": shared_dir.to_string_lossy(), "email": "bob@example.com" }));
    ok(
        &mut b,
        "comment_add",
        json!({ "doc": doc_b, "page": 1, "type": "note", "at": [30, 30], "contents": "Allowed note", "author": "Bob (bob@example.com)" }),
    );

    let bad_backup = err(
        &mut b,
        "shared_review_publish",
        json!({
            "doc": doc_b,
            "author": "Bob",
            "email": "bob@example.com",
            "folder": shared_dir.to_string_lossy(),
            "backup_dir": outside_dir.to_string_lossy(),
            "dry_run": true
        }),
    );
    assert!(bad_backup.to_string().contains("outside the write root"), "{bad_backup}");

    let published = ok(
        &mut b,
        "shared_review_publish",
        json!({
            "doc": doc_b,
            "author": "Bob",
            "email": "bob@example.com",
            "folder": shared_dir.to_string_lossy()
        }),
    );
    assert_eq!(published["wrote"], true);
    assert!(shared_dir.join("bob.at.example.com.xml").is_file());
    assert!(!outside_dir.join("bob.at.example.com.xml").exists());

    let _ = std::fs::remove_dir_all(&base);
}
