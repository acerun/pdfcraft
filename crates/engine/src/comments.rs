//! The comment list and its summary.

/// Convert `pdfcraft_annot::Summary` records into `pdfcraft_render::Annotation` records.
pub(crate) fn summaries_to_annotations(summaries: Vec<pdfcraft_annot::Summary>) -> Vec<pdfcraft_render::Annotation> {
    summaries
        .into_iter()
        .map(|s| pdfcraft_render::Annotation {
            page: s.page,
            subtype: s.subtype,
            author: s.author,
            contents: s.contents,
            modified: s.modified.as_deref().map(pdfcraft_render::pretty_date),
            modified_pdf: s.modified,
            name: s.name,
            in_reply_to: s.in_reply_to,
            parent: s.parent,
            grouped: s.grouped,
            rect: s.rect,
            color: s.color,
            index: s.index,
            state: s.state,
            quads: s.quads,
            locked: s.locked,
            intent: s.intent,
            fill_sign: s.fill_sign,
            no_rotate: s.no_rotate,
            points: s.points,
            text_box: s.text_box,
            popup: s.popup.map(|p| pdfcraft_render::Popup { rect: p.rect, open: p.open }),
        })
        .collect()
}

/// Replace all annotations in `existing` belonging to any page in `updates` with the new page
/// annotations, preserving ascending page order, then re-link replies and group text.
pub(crate) fn splice_page_summaries(existing: &mut Vec<pdfcraft_render::Annotation>, updates: Vec<(usize, Vec<pdfcraft_render::Annotation>)>) {
    if updates.is_empty() {
        return;
    }
    if updates.len() == 1 {
        if let Some((page, new_annots)) = updates.into_iter().next() {
            let start = existing.partition_point(|a| a.page < page);
            let end = existing.partition_point(|a| a.page <= page);
            existing.splice(start..end, new_annots);
        }
    } else {
        let mut by_page = std::collections::BTreeMap::new();
        for (page, annots) in updates {
            by_page.insert(page, annots);
        }
        let old = std::mem::take(existing);
        let mut out = Vec::with_capacity(old.len());
        let mut pending = by_page.into_iter().peekable();
        for annot in old {
            while let Some(&(p, _)) = pending.peek() {
                if p < annot.page {
                    if let Some((_, list)) = pending.next() {
                        out.extend(list);
                    }
                } else {
                    break;
                }
            }
            if pending.peek().is_some_and(|&(p, _)| p == annot.page) {
                continue;
            }
            out.push(annot);
        }
        for (_, list) in pending {
            out.extend(list);
        }
        *existing = out;
    }
    pdfcraft_render::link_replies(existing);
    pdfcraft_render::fill_group_text(existing);
}

/// The comment list, read from the object graph (as `inspect` lists comments).
pub(crate) fn comment_list(doc: &pdfcraft_cos::Document) -> Vec<pdfcraft_render::Annotation> {
    let mut list = summaries_to_annotations(pdfcraft_annot::summaries(doc));
    pdfcraft_render::link_replies(&mut list);
    pdfcraft_render::fill_group_text(&mut list);
    list
}

/// Order of Summarize Comments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SummarySort {
    #[default]
    Page,
    Author,
    Date,
    Type,
}

impl SummarySort {
    pub const ALL: [SummarySort; 4] = [SummarySort::Page, SummarySort::Author, SummarySort::Date, SummarySort::Type];
    pub fn name(self) -> &'static str {
        match self {
            SummarySort::Page => "Page",
            SummarySort::Author => "Author",
            SummarySort::Date => "Date",
            SummarySort::Type => "Type",
        }
    }
    pub fn parse(s: &str) -> Option<SummarySort> {
        Self::ALL.into_iter().find(|k| k.name().eq_ignore_ascii_case(s))
    }
}

/// Acrobat's name for a comment type, as comment lists show it.
pub fn comment_type_name(subtype: &str) -> &str {
    match subtype {
        "Text" => "Sticky Note",
        "FreeText" => "Text Box",
        "Highlight" => "Highlight",
        "Underline" => "Underline",
        "StrikeOut" => "Strikethrough",
        "Squiggly" => "Squiggly",
        "Square" => "Rectangle",
        "Circle" => "Oval",
        "Line" => "Line",
        "Ink" => "Pencil",
        "Polygon" => "Polygon",
        "PolyLine" => "Polygonal Line",
        "Stamp" => "Stamp",
        "Caret" => "Inserted Text",
        "FileAttachment" => "File Attachment",
        "Sound" => "Sound",
        "Redact" => "Redaction",
        other => other,
    }
}

/// [`comment_type_name`], telling replaced text, callouts, clouds and typewriter text apart by `/IT`.
pub fn comment_kind(a: &pdfcraft_render::Annotation) -> &str {
    match a.intent.as_deref() {
        Some("StrikeOutTextEdit" | "Replace") => "Replace Text",
        Some("FreehandHighlight") if a.subtype == "Ink" => "Freehand Highlight",
        Some("FreeTextCallout") => "Callout",
        Some("PolygonCloud") => "Cloud",
        Some("FreeTextTypeWriter") => "Typewriter",
        _ => comment_type_name(&a.subtype),
    }
}

/// The text of a comment summary: one block per comment (replies indented under it), with a
/// "Page N" heading when sorted by page. Checkmarks and status replies are left out, as are
/// pop-ups; the number is the comment's position on its page.
pub fn comment_summary(name: &str, all: &[pdfcraft_render::Annotation], sort: SummarySort) -> String {
    use std::fmt::Write;
    let top: Vec<&pdfcraft_render::Annotation> = all.iter().filter(|a| a.is_comment()).collect();
    // Each reply under the annotation its `/IRT` points at, in document order, gathered once.
    type Children<'a> = std::collections::HashMap<(usize, usize), Vec<&'a pdfcraft_render::Annotation>>;
    let mut children = Children::new();
    for r in all.iter().filter(|r| r.state.is_none()) {
        if let Some(parent) = r.parent {
            children.entry(parent).or_default().push(r);
        }
    }
    // Write a comment's replies, indenting each level. A reply to a reply keeps its `/IRT` on the
    // direct parent, so following one level would leave the deeper replies out of the summary.
    // A group subordinate (`/RT /Group`, ISO 32000-2 §12.5.6.2) is part of the comment, not a
    // reply: it is not written, and replies to it are written at its level, as the comment's.
    // `depth` bounds the walk; `level` is the indent.
    fn write_replies(out: &mut String, children: &Children<'_>, parent: &pdfcraft_render::Annotation, depth: usize, level: usize) {
        use std::fmt::Write;
        if depth > 64 {
            return;
        }
        for r in children.get(&(parent.page, parent.index)).into_iter().flatten() {
            if r.is_group_member() {
                write_replies(out, children, r, depth + 1, level);
                continue;
            }
            let indent = "    ".repeat(level + 1);
            let _ =
                writeln!(out, "{indent}Author: {}  Subject: Reply  Date: {}", r.author.as_deref().unwrap_or(""), r.modified.as_deref().unwrap_or(""));
            for line in r.contents.as_deref().unwrap_or("").lines() {
                let _ = writeln!(out, "{indent}{line}");
            }
            write_replies(out, children, r, depth + 1, level + 1);
        }
    }
    let mut numbered: Vec<(usize, &pdfcraft_render::Annotation)> = Vec::new();
    let mut last = usize::MAX;
    let mut n = 0;
    for a in &top {
        if a.page != last {
            last = a.page;
            n = 0;
        }
        n += 1;
        numbered.push((n, a));
    }
    match sort {
        SummarySort::Page => {}
        SummarySort::Author => numbered.sort_by(|x, y| x.1.author.cmp(&y.1.author)),
        SummarySort::Date => numbered.sort_by(|x, y| x.1.modified.cmp(&y.1.modified)),
        SummarySort::Type => numbered.sort_by(|x, y| comment_kind(x.1).cmp(comment_kind(y.1))),
    }
    let mut out = format!("Summary of Comments on {name}\n\n");
    if numbered.is_empty() {
        out.push_str("This document has no comments.\n");
        return out;
    }
    let mut heading = usize::MAX;
    for (n, a) in numbered {
        if sort == SummarySort::Page && a.page != heading {
            heading = a.page;
            let _ = writeln!(out, "Page: {}", a.page + 1);
        }
        let _ = write!(out, "Number: {n}  Author: {}  Subject: {}", a.author.as_deref().unwrap_or(""), comment_kind(a));
        if sort != SummarySort::Page {
            let _ = write!(out, "  Page: {}", a.page + 1);
        }
        let _ = writeln!(out, "  Date: {}", a.modified.as_deref().unwrap_or(""));
        if let Some(c) = a.contents.as_deref().filter(|c| !c.is_empty()) {
            let _ = writeln!(out, "{c}");
        }
        write_replies(&mut out, &children, a, 0, 0);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::splice_page_summaries;

    fn annot(page: usize, index: usize, contents: &str) -> pdfcraft_render::Annotation {
        pdfcraft_render::Annotation {
            page,
            subtype: "Text".into(),
            author: Some("Ada".into()),
            contents: Some(contents.into()),
            modified: None,
            modified_pdf: None,
            name: Some(format!("a-{page}-{index}")),
            in_reply_to: None,
            parent: None,
            grouped: false,
            rect: [0.0, 0.0, 10.0, 10.0],
            color: None,
            index,
            state: None,
            quads: Vec::new(),
            locked: false,
            intent: None,
            fill_sign: false,
            no_rotate: false,
            points: Vec::new(),
            text_box: None,
            popup: None,
        }
    }

    #[test]
    fn splice_page_summaries_updates_single_and_multiple_pages_in_order() {
        let mut list = vec![annot(0, 0, "p0"), annot(2, 0, "p2-old"), annot(5, 0, "p5")];
        splice_page_summaries(&mut list, vec![(2, vec![annot(2, 0, "p2-new"), annot(2, 1, "p2-b")])]);
        let summary: Vec<(usize, &str)> = list.iter().map(|a| (a.page, a.contents.as_deref().unwrap_or(""))).collect();
        assert_eq!(summary, vec![(0, "p0"), (2, "p2-new"), (2, "p2-b"), (5, "p5")]);

        // Multi-page splice: remove page 2, insert new page 1 and page 7, replace page 5.
        splice_page_summaries(
            &mut list,
            vec![(5, vec![annot(5, 0, "p5-new")]), (1, vec![annot(1, 0, "p1")]), (2, vec![]), (7, vec![annot(7, 0, "p7")])],
        );
        let summary: Vec<(usize, &str)> = list.iter().map(|a| (a.page, a.contents.as_deref().unwrap_or(""))).collect();
        assert_eq!(summary, vec![(0, "p0"), (1, "p1"), (5, "p5-new"), (7, "p7")]);
    }
}
