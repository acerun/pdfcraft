//! Per-page split comment layer for fast annotation compositing over a cached base page raster.
//!
//! `hayro-interpret`'s `hide_comments: true` renders everything on a page *except* visible comment
//! annotations (keeping form `Widget`s, `Link`s and non-comment content). This module builds the
//! exact complement: minimal 1-page micro-PDFs holding only the visible comments of a single page,
//! split into consecutive Z-order runs of `Normal` (alpha-over on transparent) and `Multiply`
//! (multiply on opaque white) passes. Pages with exotic blend modes or optional-content-gated
//! comments signal [`PageCommentLayer::needs_full_fallback`] so callers render the full page.

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

use pdfcraft_cos::{Dict, Document, ObjRef, Object, SaveOptions, Stream, write_full};

use super::appearance;
use super::create::num_array;
use super::draw::{AppearanceCache, Built, PASS_BUDGET, page_with_inherited_boxes};
use super::info::final_ref;
use super::lookup::{annotation_flags, annots};
use super::types::{FLAG_HIDDEN, FLAG_NO_VIEW};

/// Maximum indirect-reference hops followed while inspecting blend modes and appearance entries.
const MAX_BM_REF_DEPTH: usize = 8;

/// Maximum nested Form XObject / tiling-pattern depth walked while inspecting blend modes.
const MAX_FORM_DEPTH: usize = 4;

/// Maximum object-graph copy depth when cloning an annotation subgraph into a micro-PDF.
const MAX_COPY_DEPTH: usize = 64;

/// Maximum `/Parent` hops walked to inherit page `/MediaBox`, `/CropBox` and `/Rotate`.
const MAX_PARENT_DEPTH: usize = 64;

/// Back-pointer and non-visual keys omitted from copied annotation dictionaries so a micro-PDF
/// never drags in the source page tree, sibling annotations, replies, pop-ups, actions or
/// embedded-file payloads.
const STRIP_ANNOT_KEYS: [&[u8]; 12] = [b"P", b"Parent", b"Popup", b"IRT", b"StructParent", b"OC", b"A", b"AA", b"Dest", b"FS", b"Sound", b"ExData"];

/// One compositing pass of a page's comment layer.
#[derive(Clone, Debug)]
pub struct CommentLayerPass {
    /// `true` => render on opaque white `[255, 255, 255, 255]` and multiply onto cached `base_rgba`.
    /// `false` => render on transparent `[0, 0, 0, 0]` and alpha-over composite onto `base_rgba`.
    pub multiply: bool,
    /// Minimal 1-page PDF (typically 2-40 KB) containing only this pass's comment annotations.
    pub pdf: Arc<Vec<u8>>,
}

/// Split comment-layer passes for one page.
#[derive(Clone, Debug)]
pub struct PageCommentLayer {
    pub passes: Vec<CommentLayerPass>,
    /// `true` when any visible comment uses a blend mode other than Normal/Compatible/Multiply
    /// or an appearance that cannot be cleanly split; caller falls back to full-page render.
    pub needs_full_fallback: bool,
}

fn fallback_layer() -> PageCommentLayer {
    PageCommentLayer { passes: Vec::new(), needs_full_fallback: true }
}

/// Build the minimal per-pass comment-layer micro-PDFs for `page_ref`, representing the exact
/// complement of `hayro-interpret`'s `hide_comments: true`.
///
/// Returns `None` when `page_ref` has no visible comment annotations.
pub fn build_page_comment_layer(doc: &Document, page_ref: ObjRef, appearances: &mut AppearanceCache) -> Option<PageCommentLayer> {
    let prepared = match prepare_page_annots(doc, page_ref, appearances) {
        Ok(list) if list.is_empty() => return None,
        Ok(list) => list,
        Err(FullFallback) => return Some(fallback_layer()),
    };
    let page_geometry = collect_page_geometry(doc, page_ref);
    let mut passes = Vec::new();
    for run in prepared.chunk_by(|a, b| a.multiply == b.multiply) {
        let Some(first) = run.first() else {
            continue;
        };
        let Ok(pdf) = build_pass_pdf(doc, &page_geometry, run) else {
            return Some(fallback_layer());
        };
        passes.push(CommentLayerPass { multiply: first.multiply, pdf });
    }
    Some(PageCommentLayer { passes, needs_full_fallback: false })
}

// ── annotation filtering & blend-mode classification ────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlendKind {
    Normal,
    Multiply,
    Exotic,
}

impl BlendKind {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Exotic, _) | (_, Self::Exotic) => Self::Exotic,
            (Self::Multiply, _) | (_, Self::Multiply) => Self::Multiply,
            (Self::Normal, Self::Normal) => Self::Normal,
        }
    }
}

enum Resolved<'a> {
    Borrowed(&'a Object),
    Owned(Arc<Object>),
}

impl Deref for Resolved<'_> {
    type Target = Object;

    fn deref(&self) -> &Object {
        match self {
            Self::Borrowed(o) => o,
            Self::Owned(o) => o,
        }
    }
}

/// Follow indirect references up to `max_depth` hops without cloning the target object; returns
/// `None` if the chain exceeds `max_depth` (e.g. a reference cycle).
fn resolve_bounded<'a>(doc: &Document, obj: &'a Object, max_depth: usize) -> Option<Resolved<'a>> {
    let &Object::Ref(mut r) = obj else {
        return Some(Resolved::Borrowed(obj));
    };
    for _ in 0..max_depth {
        let next = doc.get(r);
        match Object::as_ref(&next) {
            Some(target) => r = target,
            None => return Some(Resolved::Owned(next)),
        }
    }
    None
}

/// Resolve an indirect reference to its terminal `ObjRef` within `max_depth` hops.
fn resolve_ref_target(doc: &Document, obj: &Object, max_depth: usize) -> Option<ObjRef> {
    let &Object::Ref(mut r) = obj else {
        return None;
    };
    for _ in 0..max_depth {
        match Object::as_ref(&doc.get(r)) {
            Some(next) => r = next,
            None => return Some(r),
        }
    }
    None
}

fn classify_bm_name(name: &[u8]) -> BlendKind {
    match name {
        b"Normal" | b"Compatible" => BlendKind::Normal,
        b"Multiply" => BlendKind::Multiply,
        _ => BlendKind::Exotic,
    }
}

fn classify_bm(doc: &Document, obj: &Object, depth: usize) -> BlendKind {
    if depth > MAX_BM_REF_DEPTH {
        return BlendKind::Exotic;
    }
    match obj {
        Object::Ref(r) => classify_bm(doc, &doc.get(*r), depth + 1),
        Object::Null => BlendKind::Normal,
        Object::Name(name) => classify_bm_name(name),
        Object::Array(items) => {
            let mut kind = BlendKind::Normal;
            for item in items {
                kind = kind.merge(classify_bm(doc, item, depth + 1));
                if kind == BlendKind::Exotic {
                    return BlendKind::Exotic;
                }
            }
            kind
        }
        _ => BlendKind::Exotic,
    }
}

fn inspect_ext_gstate(doc: &Document, gs_map_obj: &Object) -> BlendKind {
    let Some(resolved) = resolve_bounded(doc, gs_map_obj, MAX_BM_REF_DEPTH) else {
        return BlendKind::Exotic;
    };
    let Some(gs_map) = resolved.as_dict() else {
        return BlendKind::Normal;
    };
    let mut kind = BlendKind::Normal;
    for (_, gs_entry) in gs_map.iter() {
        let Some(gs_obj) = resolve_bounded(doc, gs_entry, MAX_BM_REF_DEPTH) else {
            return BlendKind::Exotic;
        };
        if let Some(bm) = gs_obj.as_dict().and_then(|d| d.get(b"BM")) {
            kind = kind.merge(classify_bm(doc, bm, 0));
            if kind == BlendKind::Exotic {
                return BlendKind::Exotic;
            }
        }
    }
    kind
}

fn inspect_nested_streams(doc: &Document, map_obj: &Object, forms_only: bool, form_depth: usize, visited_forms: &mut HashSet<ObjRef>) -> BlendKind {
    let Some(resolved) = resolve_bounded(doc, map_obj, MAX_BM_REF_DEPTH) else {
        return BlendKind::Exotic;
    };
    let Some(map) = resolved.as_dict() else {
        return BlendKind::Normal;
    };
    let mut kind = BlendKind::Normal;
    for (_, entry) in map.iter() {
        if let Some(target_ref) = resolve_ref_target(doc, entry, MAX_BM_REF_DEPTH)
            && !visited_forms.insert(target_ref)
        {
            continue;
        }
        let Some(obj) = resolve_bounded(doc, entry, MAX_BM_REF_DEPTH) else {
            return BlendKind::Exotic;
        };
        let Object::Stream(sub) = &*obj else { continue };
        if forms_only
            && !sub.dict.get(b"Subtype").and_then(|o| resolve_bounded(doc, o, MAX_BM_REF_DEPTH)).is_some_and(|o| o.as_name() == Some(b"Form"))
        {
            continue;
        }
        kind = kind.merge(inspect_form_stream(doc, sub, form_depth + 1, visited_forms));
        if kind == BlendKind::Exotic {
            return BlendKind::Exotic;
        }
    }
    kind
}

fn inspect_form_stream(doc: &Document, stream: &Stream, form_depth: usize, visited_forms: &mut HashSet<ObjRef>) -> BlendKind {
    if form_depth > MAX_FORM_DEPTH || stream.dict.contains(b"OC") {
        return BlendKind::Exotic;
    }
    let Some(res_obj) = stream.dict.get(b"Resources") else {
        return BlendKind::Normal;
    };
    let Some(res) = resolve_bounded(doc, res_obj, MAX_BM_REF_DEPTH) else {
        return BlendKind::Exotic;
    };
    let Some(res_dict) = res.as_dict() else {
        return BlendKind::Normal;
    };
    let mut kind = BlendKind::Normal;
    if let Some(gs) = res_dict.get(b"ExtGState") {
        kind = kind.merge(inspect_ext_gstate(doc, gs));
        if kind == BlendKind::Exotic {
            return BlendKind::Exotic;
        }
    }
    if let Some(xo) = res_dict.get(b"XObject") {
        kind = kind.merge(inspect_nested_streams(doc, xo, true, form_depth, visited_forms));
        if kind == BlendKind::Exotic {
            return BlendKind::Exotic;
        }
    }
    if let Some(pat) = res_dict.get(b"Pattern") {
        kind = kind.merge(inspect_nested_streams(doc, pat, false, form_depth, visited_forms));
    }
    kind
}

fn inspect_ap_entry(doc: &Document, entry: &Object, visited_forms: &mut HashSet<ObjRef>) -> BlendKind {
    if let Some(target_ref) = resolve_ref_target(doc, entry, MAX_BM_REF_DEPTH)
        && !visited_forms.insert(target_ref)
    {
        return BlendKind::Normal;
    }
    let Some(resolved) = resolve_bounded(doc, entry, MAX_BM_REF_DEPTH) else {
        return BlendKind::Exotic;
    };
    match &*resolved {
        Object::Stream(stream) => inspect_form_stream(doc, stream, 0, visited_forms),
        _ => BlendKind::Normal,
    }
}

fn inspect_ap_normal(doc: &Document, d: &Dict, ap_n: &Object) -> BlendKind {
    let mut visited = HashSet::new();
    if let Some(target_ref) = resolve_ref_target(doc, ap_n, MAX_BM_REF_DEPTH) {
        visited.insert(target_ref);
    }
    let Some(resolved) = resolve_bounded(doc, ap_n, MAX_BM_REF_DEPTH) else {
        return BlendKind::Exotic;
    };
    match &*resolved {
        Object::Stream(stream) => inspect_form_stream(doc, stream, 0, &mut visited),
        Object::Dict(states) => {
            let state_name = d.get(b"AS").and_then(|o| resolve_bounded(doc, o, MAX_BM_REF_DEPTH)).and_then(|o| o.as_name().map(ToOwned::to_owned));
            if let Some(name) = state_name
                && let Some(entry) = states.get(&name)
            {
                return inspect_ap_entry(doc, entry, &mut visited);
            }
            let mut kind = BlendKind::Normal;
            for (_, entry) in states.iter() {
                kind = kind.merge(inspect_ap_entry(doc, entry, &mut visited));
                if kind == BlendKind::Exotic {
                    return BlendKind::Exotic;
                }
            }
            kind
        }
        _ => BlendKind::Normal,
    }
}

fn inspect_annot_blend(doc: &Document, d: &Dict, subtype: Option<&[u8]>, ap_n: Option<&Object>, built: Option<&Built>) -> BlendKind {
    let mut kind = d.get(b"BM").map_or(BlendKind::Normal, |bm| classify_bm(doc, bm, 0));
    if kind == BlendKind::Exotic {
        return BlendKind::Exotic;
    }
    if subtype == Some(b"Highlight") {
        kind = kind.merge(BlendKind::Multiply);
    }
    let ap_kind = if let Some(built) = built {
        inspect_form_stream(doc, built.stream(), 0, &mut HashSet::new())
    } else if let Some(ap_n) = ap_n {
        inspect_ap_normal(doc, d, ap_n)
    } else {
        BlendKind::Normal
    };
    kind.merge(ap_kind)
}

enum NormalAp {
    Present(Object),
    Missing,
    Malformed,
}

fn find_normal_appearance(doc: &Document, d: &Dict) -> NormalAp {
    let Some(ap_raw) = d.get(b"AP") else {
        return NormalAp::Missing;
    };
    let Some(ap) = resolve_bounded(doc, ap_raw, MAX_BM_REF_DEPTH) else {
        return NormalAp::Malformed;
    };
    let Some(n_obj) = ap.as_dict().and_then(|ap_dict| ap_dict.get(b"N")) else {
        return NormalAp::Missing;
    };
    let Some(resolved) = resolve_bounded(doc, n_obj, MAX_BM_REF_DEPTH) else {
        return NormalAp::Malformed;
    };
    match &*resolved {
        Object::Stream(_) | Object::Dict(_) => NormalAp::Present(n_obj.clone()),
        _ => NormalAp::Missing,
    }
}

struct FullFallback;

struct PreparedAnnot {
    dict: Dict,
    synthesized: Option<Built>,
    multiply: bool,
}

/// Filter, optionally synthesize `/AP /N`, and classify one `/Annots` entry.
/// Returns `Ok(None)` when skipped, `Ok(Some(_))` when included, or `Err(FullFallback)` to
/// request full-page fallback.
fn prepare_one_annot(
    doc: &Document,
    page_ref: ObjRef,
    entry: &Object,
    appearances: &mut AppearanceCache,
    page_crop: &mut Option<[f64; 4]>,
    budget: &mut usize,
) -> Result<Option<PreparedAnnot>, FullFallback> {
    let own_ref = entry.as_ref().map(|r| final_ref(doc, r));
    let resolved = own_ref.map_or_else(|| doc.resolve(entry), |r| doc.get(r));
    let Some(d) = resolved.as_dict() else {
        return Ok(None);
    };
    let subtype_obj = d.get(b"Subtype").map(|o| doc.resolve(o));
    let subtype = subtype_obj.as_deref().and_then(Object::as_name);
    if matches!(subtype, Some(b"Widget" | b"Link" | b"Popup")) {
        return Ok(None);
    }
    let is_group = d.get(b"RT").is_some_and(|o| doc.resolve(o).as_name() == Some(b"Group"));
    if d.contains(b"IRT") && !is_group {
        return Ok(None);
    }
    if annotation_flags(doc, d) & (FLAG_HIDDEN | FLAG_NO_VIEW) != 0 {
        return Ok(None);
    }
    if d.contains(b"OC") {
        return Err(FullFallback);
    }
    let (ap_n, synthesized) = match find_normal_appearance(doc, d) {
        NormalAp::Malformed => return Err(FullFallback),
        NormalAp::Present(n_obj) => (Some(n_obj), None),
        NormalAp::Missing => {
            let crop =
                appearance::is_drawn_from_points(d).then(|| *page_crop.get_or_insert_with(|| page_with_inherited_boxes(doc, page_ref).crop(doc)));
            let built = appearances.get_or_build(doc, own_ref, d, crop, budget);
            (None, built)
        }
    };
    let kind = inspect_annot_blend(doc, d, subtype, ap_n.as_ref(), synthesized.as_ref());
    if kind == BlendKind::Exotic {
        return Err(FullFallback);
    }
    Ok(Some(PreparedAnnot { dict: d.clone(), synthesized, multiply: kind == BlendKind::Multiply }))
}

fn prepare_page_annots(doc: &Document, page_ref: ObjRef, appearances: &mut AppearanceCache) -> Result<Vec<PreparedAnnot>, FullFallback> {
    let list = annots(doc, page_ref);
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let mut prepared = Vec::new();
    let mut page_crop = None;
    let mut budget = PASS_BUDGET;
    for entry in &list {
        if let Some(item) = prepare_one_annot(doc, page_ref, entry, appearances, &mut page_crop, &mut budget)? {
            prepared.push(item);
        }
    }
    Ok(prepared)
}

// ── micro-PDF construction ──────────────────────────────────────────────────────────────────

/// Resolve `/MediaBox`, `/CropBox` and `/Rotate` (inherited up `/Parent` up to depth 64) and
/// `/UserUnit` (direct on the leaf page only, ISO 32000-2 §7.7.3.3).
fn collect_page_geometry(doc: &Document, page_ref: ObjRef) -> Dict {
    let mut out = Dict::new();
    let page_obj = doc.get(page_ref);
    let Some(page_dict) = page_obj.as_dict() else {
        return out;
    };
    if let Some(u) = page_dict.get(b"UserUnit") {
        out.set(b"UserUnit".to_vec(), u.clone());
    }
    let inherited_keys: [&[u8]; 3] = [b"MediaBox", b"CropBox", b"Rotate"];
    for key in inherited_keys {
        if let Some(v) = page_dict.get(key) {
            out.set(key.to_vec(), v.clone());
        }
    }
    let mut seen = HashSet::from([page_ref]);
    let mut up = page_dict.reference(b"Parent");
    while let Some(node) = up {
        if seen.len() > MAX_PARENT_DEPTH || !seen.insert(node) || inherited_keys.iter().all(|k| out.contains(k)) {
            break;
        }
        let obj = doc.get(node);
        let Some(d) = obj.as_dict() else { break };
        for key in inherited_keys {
            if !out.contains(key)
                && let Some(v) = d.get(key)
            {
                out.set(key.to_vec(), v.clone());
            }
        }
        up = d.reference(b"Parent");
    }
    out
}

#[derive(Debug)]
struct CopyAbort;

struct SubgraphCopier<'a> {
    src: &'a Document,
    map: HashMap<ObjRef, ObjRef>,
    depth: usize,
}

impl<'a> SubgraphCopier<'a> {
    fn new(src: &'a Document) -> Self {
        Self { src, map: HashMap::new(), depth: 0 }
    }

    fn copy_ref(&mut self, dst: &mut Document, r: ObjRef) -> Result<Object, CopyAbort> {
        if let Some(&mapped) = self.map.get(&r) {
            return Ok(Object::Ref(mapped));
        }
        if self.depth >= MAX_COPY_DEPTH {
            return Err(CopyAbort);
        }
        let obj = self.src.get(r);
        // Never follow a stray pointer into the source catalog or page tree.
        if obj.as_dict().is_some_and(|d| matches!(d.name(b"Type"), Some(b"Catalog" | b"Pages" | b"Page"))) {
            return Ok(Object::Null);
        }
        let new_ref = dst.add(Object::Null);
        self.map.insert(r, new_ref);
        self.depth += 1;
        let copied = self.copy_object_inner(dst, &obj);
        self.depth = self.depth.saturating_sub(1);
        let copied = copied?;
        dst.set(new_ref, copied);
        Ok(Object::Ref(new_ref))
    }

    fn copy_value(&mut self, dst: &mut Document, o: &Object) -> Result<Object, CopyAbort> {
        match o {
            Object::Ref(r) => self.copy_ref(dst, *r),
            Object::Array(_) | Object::Dict(_) | Object::Stream(_) => {
                if self.depth >= MAX_COPY_DEPTH {
                    return Err(CopyAbort);
                }
                self.depth += 1;
                let copied = self.copy_object_inner(dst, o);
                self.depth = self.depth.saturating_sub(1);
                copied
            }
            _ => Ok(o.clone()),
        }
    }

    fn copy_object_inner(&mut self, dst: &mut Document, o: &Object) -> Result<Object, CopyAbort> {
        match o {
            Object::Ref(r) => self.copy_ref(dst, *r),
            Object::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.copy_value(dst, item)?);
                }
                Ok(Object::Array(out))
            }
            Object::Dict(d) => self.copy_dict(dst, d).map(Object::Dict),
            Object::Stream(s) => {
                if self.src.reads_as_stored(s) {
                    return Err(CopyAbort);
                }
                let dict = self.copy_dict(dst, &s.dict)?;
                let mut copied = s.clone();
                copied.dict = dict;
                Ok(Object::Stream(copied))
            }
            _ => Ok(o.clone()),
        }
    }

    fn copy_dict(&mut self, dst: &mut Document, d: &Dict) -> Result<Dict, CopyAbort> {
        let mut out = Dict::new();
        for (k, v) in d.iter() {
            out.set(k.clone(), self.copy_value(dst, v)?);
        }
        Ok(out)
    }

    fn copy_ap_normal_only(&mut self, dst: &mut Document, v: &Object) -> Result<Option<Object>, CopyAbort> {
        let Some(ap_resolved) = resolve_bounded(self.src, v, MAX_BM_REF_DEPTH) else {
            return Err(CopyAbort);
        };
        let Some(normal) = ap_resolved.as_dict().and_then(|ap_dict| ap_dict.get(b"N")) else {
            return Ok(None);
        };
        let mut clean = Dict::new();
        clean.set(b"N".to_vec(), self.copy_value(dst, normal)?);
        Ok(Some(Object::Dict(clean)))
    }

    fn copy_annot(&mut self, dst: &mut Document, annot: &Dict, synthesized: Option<&Built>) -> Result<ObjRef, CopyAbort> {
        let mut out = Dict::new();
        for (k, v) in annot.iter() {
            if STRIP_ANNOT_KEYS.contains(&k.as_slice()) {
                continue;
            }
            if synthesized.is_some() && matches!(k.as_slice(), b"AP" | b"AS") {
                continue;
            }
            if k.as_slice() == b"AP" {
                if let Some(ap) = self.copy_ap_normal_only(dst, v)? {
                    out.set(k.clone(), ap);
                }
                continue;
            }
            out.set(k.clone(), self.copy_value(dst, v)?);
        }
        if let Some(built) = synthesized {
            let mut stream = built.stream().clone();
            stream.dict = self.copy_dict(dst, &stream.dict)?;
            pdfcraft_fonts::shaped_text::store_streams(dst, &mut stream.dict);
            let ap_ref = dst.add(Object::Stream(stream));
            built.apply_dict_adjustments(&mut out, ap_ref);
        }
        Ok(dst.add(Object::Dict(out)))
    }
}

fn build_pass_pdf(doc: &Document, page_geometry: &Dict, annots_in_pass: &[PreparedAnnot]) -> Result<Arc<Vec<u8>>, CopyAbort> {
    let mut micro = Document::new_empty();
    let pages_ref = micro.root().and_then(|r| micro.get(r).as_dict().and_then(|d| d.reference(b"Pages"))).ok_or(CopyAbort)?;
    let mut copier = SubgraphCopier::new(doc);

    let mut page_dict = Dict::new();
    page_dict.set(b"Type".to_vec(), Object::name("Page"));
    page_dict.set(b"Parent".to_vec(), Object::Ref(pages_ref));
    for (k, v) in page_geometry.iter() {
        page_dict.set(k.clone(), copier.copy_value(&mut micro, v)?);
    }
    if !page_dict.contains(b"MediaBox") {
        page_dict.set(b"MediaBox".to_vec(), num_array(&[0.0, 0.0, 612.0, 792.0]));
    }

    let mut copied_annots = Vec::with_capacity(annots_in_pass.len());
    for item in annots_in_pass {
        let r = copier.copy_annot(&mut micro, &item.dict, item.synthesized.as_ref())?;
        copied_annots.push(Object::Ref(r));
    }
    page_dict.set(b"Annots".to_vec(), Object::Array(copied_annots));

    let page_obj = micro.add(Object::Dict(page_dict));
    micro
        .update_dict(pages_ref, |d| {
            d.set(b"Count".to_vec(), Object::Int(1));
            d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(page_obj)]));
        })
        .map_err(|_| CopyAbort)?;

    let bytes = write_full(&micro, &SaveOptions::default()).map_err(|_| CopyAbort)?;
    Ok(Arc::new(bytes))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pdfcraft_cos::{Dict, Document, ObjRef, Object, Stream};

    use super::{AppearanceCache, FLAG_HIDDEN, FLAG_NO_VIEW, build_page_comment_layer};
    use crate::{Markup, Meta, NOTE_SIZE, NewAnnotation, NoteIcon, Shape, Style, add_annotation, add_reply, page_ref, rect_quad, set_annots};

    fn rect_arr(x0: f64, y0: f64, x1: f64, y1: f64) -> Object {
        Object::Array(vec![Object::Real(x0), Object::Real(y0), Object::Real(x1), Object::Real(y1)])
    }

    fn single_page_doc() -> (Document, ObjRef) {
        let mut doc = Document::new_empty();
        let root = doc.root().expect("catalog");
        let pages = doc.get(root).as_dict().and_then(|d| d.reference(b"Pages")).expect("pages");
        // Put /MediaBox and /Rotate on the parent /Pages node to test inheritance too.
        doc.update_dict(pages, |d| {
            d.set(b"MediaBox".to_vec(), rect_arr(0.0, 0.0, 612.0, 792.0));
            d.set(b"Rotate".to_vec(), Object::Int(90));
        })
        .expect("update pages");
        let mut page = Dict::new();
        page.set(b"Type".to_vec(), Object::name("Page"));
        page.set(b"Parent".to_vec(), Object::Ref(pages));
        page.set(b"CropBox".to_vec(), rect_arr(10.0, 10.0, 600.0, 780.0));
        page.set(b"UserUnit".to_vec(), Object::Real(2.0));
        // Attach a large page content stream that must NOT leak into the comment micro-PDF.
        let big_content = Stream::from_raw(Dict::new(), vec![b' '; 60_000]);
        let content_ref = doc.add(Object::Stream(big_content));
        page.set(b"Contents".to_vec(), Object::Ref(content_ref));
        let p0 = doc.add(Object::Dict(page));
        doc.update_dict(pages, |d| {
            d.set(b"Count".to_vec(), Object::Int(1));
            d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(p0)]));
        })
        .expect("link page");
        (doc, p0)
    }

    fn meta(id: &str) -> Meta {
        Meta { date: Some("D:20261001120000Z".into()), id: id.into() }
    }

    fn add_highlight(doc: &mut Document, id: &str) {
        add_annotation(
            doc,
            &NewAnnotation {
                page: 0,
                shape: Shape::TextMarkup { kind: Markup::Highlight, quads: vec![rect_quad([40.0, 600.0, 180.0, 620.0])] },
                style: Style::default(),
                contents: "Highlighted".into(),
                author: "Ada".into(),
            },
            &meta(id),
        )
        .expect("add highlight");
    }

    fn add_note(doc: &mut Document, id: &str) -> usize {
        add_annotation(
            doc,
            &NewAnnotation {
                page: 0,
                shape: Shape::Note { at: [100.0, 700.0], icon: NoteIcon::Comment },
                style: Style::default(),
                contents: "Note".into(),
                author: "Ada".into(),
            },
            &meta(id),
        )
        .expect("add note")
    }

    fn form_with_bm(doc: &mut Document, bm: Object) -> ObjRef {
        let mut gs = Dict::new();
        gs.set(b"Type".to_vec(), Object::name("ExtGState"));
        gs.set(b"BM".to_vec(), bm);
        let mut ext = Dict::new();
        ext.set(b"GS0".to_vec(), Object::Dict(gs));
        let mut res = Dict::new();
        res.set(b"ExtGState".to_vec(), Object::Dict(ext));
        let mut fd = Dict::new();
        fd.set(b"Type".to_vec(), Object::name("XObject"));
        fd.set(b"Subtype".to_vec(), Object::name("Form"));
        fd.set(b"BBox".to_vec(), rect_arr(0.0, 0.0, 20.0, 20.0));
        fd.set(b"Resources".to_vec(), Object::Dict(res));
        doc.add(Object::Stream(Stream::flate(fd, b"/GS0 gs 1 0 0 rg 0 0 20 20 re f")))
    }

    #[test]
    fn empty_page_and_non_visible_or_non_comment_annots_return_none() {
        let (mut doc, p0) = single_page_doc();
        let mut cache = AppearanceCache::default();
        assert!(build_page_comment_layer(&doc, p0, &mut cache).is_none());

        // Add Widget, Link, Popup, Hidden comment, NoView comment and a reply.
        let mut annots = Vec::new();
        for subtype in ["Widget", "Link", "Popup"] {
            let mut d = Dict::new();
            d.set(b"Type".to_vec(), Object::name("Annot"));
            d.set(b"Subtype".to_vec(), Object::name(subtype));
            d.set(b"Rect".to_vec(), rect_arr(0.0, 0.0, 20.0, 20.0));
            annots.push(Object::Ref(doc.add(Object::Dict(d))));
        }
        for flag in [FLAG_HIDDEN, FLAG_NO_VIEW] {
            let mut d = Dict::new();
            d.set(b"Type".to_vec(), Object::name("Annot"));
            d.set(b"Subtype".to_vec(), Object::name("Square"));
            d.set(b"Rect".to_vec(), rect_arr(0.0, 0.0, 20.0, 20.0));
            d.set(b"F".to_vec(), Object::Int(flag));
            annots.push(Object::Ref(doc.add(Object::Dict(d))));
        }
        let target = annots[3].clone();
        let mut reply = Dict::new();
        reply.set(b"Type".to_vec(), Object::name("Annot"));
        reply.set(b"Subtype".to_vec(), Object::name("Text"));
        reply.set(b"Rect".to_vec(), rect_arr(0.0, 0.0, 20.0, 20.0));
        reply.set(b"IRT".to_vec(), target);
        annots.push(Object::Ref(doc.add(Object::Dict(reply))));

        set_annots(&mut doc, p0, annots).expect("set annots");
        assert!(build_page_comment_layer(&doc, p0, &mut cache).is_none());
    }

    #[test]
    fn highlight_and_sticky_note_build_two_tiny_valid_passes_preserving_geometry() {
        let (mut doc, p0) = single_page_doc();
        add_highlight(&mut doc, "h1");
        let note_idx = add_note(&mut doc, "n1");
        // Replies to the note must be omitted from the comment layer.
        add_reply(&mut doc, 0, note_idx, "Reply text", "Bob", &meta("r1")).expect("reply");

        let mut cache = AppearanceCache::default();
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("comment layer");
        assert!(!layer.needs_full_fallback);
        assert_eq!(layer.passes.len(), 2);
        assert!(layer.passes[0].multiply, "highlight pass must multiply");
        assert!(!layer.passes[1].multiply, "sticky note pass must alpha-over");

        for (i, pass) in layer.passes.iter().enumerate() {
            assert!(pass.pdf.len() < 10_000, "pass {i} micro-PDF should stay tiny without page contents, got {} B", pass.pdf.len());
            hayro_syntax::Pdf::new(pass.pdf.as_ref().clone()).unwrap_or_else(|e| panic!("pass {i} rejected by hayro-syntax: {e:?}"));
            let micro = Document::open(Arc::clone(&pass.pdf)).expect("micro opens");
            let mp = page_ref(&micro, 0).expect("micro has 1 page");
            let pd = micro.get(mp).as_dict().cloned().expect("page dict");
            assert!(!pd.contains(b"Contents"), "micro page must not copy page Contents");
            assert!(pd.contains(b"MediaBox"), "inherited MediaBox copied");
            assert!(pd.contains(b"CropBox"), "CropBox copied");
            assert_eq!(pd.get(b"Rotate").and_then(Object::as_int), Some(90), "inherited Rotate copied");
            assert_eq!(pd.get(b"UserUnit").and_then(Object::as_f64), Some(2.0), "UserUnit copied");
            let list = super::annots(&micro, mp);
            assert_eq!(list.len(), 1, "each pass holds exactly one visible comment");
            let ad = micro.resolve(&list[0]).as_dict().cloned().expect("annot dict");
            assert!(!ad.contains(b"P") && !ad.contains(b"Popup") && !ad.contains(b"IRT"));
        }
    }

    #[test]
    fn consecutive_runs_coalesce_and_interleaved_z_order_splits() {
        let (mut doc, p0) = single_page_doc();
        add_highlight(&mut doc, "h1");
        add_highlight(&mut doc, "h2");
        add_note(&mut doc, "n1");
        add_highlight(&mut doc, "h3");

        let mut cache = AppearanceCache::default();
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("layer");
        assert!(!layer.needs_full_fallback);
        let flags: Vec<bool> = layer.passes.iter().map(|p| p.multiply).collect();
        assert_eq!(flags, vec![true, false, true]);

        let p0_doc = Document::open(Arc::clone(&layer.passes[0].pdf)).expect("pass 0");
        let p0_page = page_ref(&p0_doc, 0).expect("page 0");
        assert_eq!(super::annots(&p0_doc, p0_page).len(), 2, "two consecutive highlights coalesce");
    }

    #[test]
    fn exotic_blend_modes_nested_forms_and_oc_trigger_full_fallback() {
        // 1. Direct exotic /BM name.
        let (mut doc, p0) = single_page_doc();
        let form = form_with_bm(&mut doc, Object::name("Screen"));
        let mut ap = Dict::new();
        ap.set(b"N".to_vec(), Object::Ref(form));
        let mut annot = Dict::new();
        annot.set(b"Type".to_vec(), Object::name("Annot"));
        annot.set(b"Subtype".to_vec(), Object::name("Square"));
        annot.set(b"Rect".to_vec(), rect_arr(10.0, 10.0, 50.0, 50.0));
        annot.set(b"AP".to_vec(), Object::Dict(ap));
        let r = doc.add(Object::Dict(annot));
        set_annots(&mut doc, p0, vec![Object::Ref(r)]).expect("annots");
        let mut cache = AppearanceCache::default();
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("fallback");
        assert!(layer.needs_full_fallback);
        assert!(layer.passes.is_empty());

        // 2. Nested Form XObject carrying exotic /BM array.
        let (mut doc, p0) = single_page_doc();
        let inner = form_with_bm(&mut doc, Object::Array(vec![Object::name("Difference"), Object::name("Normal")]));
        let mut xo = Dict::new();
        xo.set(b"Inner".to_vec(), Object::Ref(inner));
        let mut res = Dict::new();
        res.set(b"XObject".to_vec(), Object::Dict(xo));
        let mut outer_d = Dict::new();
        outer_d.set(b"Type".to_vec(), Object::name("XObject"));
        outer_d.set(b"Subtype".to_vec(), Object::name("Form"));
        outer_d.set(b"BBox".to_vec(), rect_arr(0.0, 0.0, 20.0, 20.0));
        outer_d.set(b"Resources".to_vec(), Object::Dict(res));
        let outer = doc.add(Object::Stream(Stream::flate(outer_d, b"/Inner Do")));
        let mut ap = Dict::new();
        ap.set(b"N".to_vec(), Object::Ref(outer));
        let mut annot = Dict::new();
        annot.set(b"Type".to_vec(), Object::name("Annot"));
        annot.set(b"Subtype".to_vec(), Object::name("Stamp"));
        annot.set(b"Rect".to_vec(), rect_arr(10.0, 10.0, 50.0, 50.0));
        annot.set(b"AP".to_vec(), Object::Dict(ap));
        let r = doc.add(Object::Dict(annot));
        set_annots(&mut doc, p0, vec![Object::Ref(r)]).expect("annots");
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("nested fallback");
        assert!(layer.needs_full_fallback);
        assert!(layer.passes.is_empty());

        // 3. Optional Content (`/OC`) on comment triggers fallback.
        let (mut doc, p0) = single_page_doc();
        let mut ocg = Dict::new();
        ocg.set(b"Type".to_vec(), Object::name("OCG"));
        let ocg_ref = doc.add(Object::Dict(ocg));
        let form = form_with_bm(&mut doc, Object::name("Normal"));
        let mut ap = Dict::new();
        ap.set(b"N".to_vec(), Object::Ref(form));
        let mut annot = Dict::new();
        annot.set(b"Type".to_vec(), Object::name("Annot"));
        annot.set(b"Subtype".to_vec(), Object::name("Square"));
        annot.set(b"Rect".to_vec(), rect_arr(10.0, 10.0, 50.0, 50.0));
        annot.set(b"AP".to_vec(), Object::Dict(ap));
        annot.set(b"OC".to_vec(), Object::Ref(ocg_ref));
        let r = doc.add(Object::Dict(annot));
        set_annots(&mut doc, p0, vec![Object::Ref(r)]).expect("annots");
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("oc fallback");
        assert!(layer.needs_full_fallback);
        assert!(layer.passes.is_empty());
    }

    #[test]
    fn missing_ap_synthesizes_using_cache_without_mutating_source_doc() {
        let (mut doc, p0) = single_page_doc();
        let mut raw_note = Dict::new();
        raw_note.set(b"Type".to_vec(), Object::name("Annot"));
        raw_note.set(b"Subtype".to_vec(), Object::name("Text"));
        raw_note.set(b"Rect".to_vec(), rect_arr(10.0, 650.0, 200.0, 700.0));
        raw_note.set(b"C".to_vec(), Object::Array(vec![Object::Real(1.0), Object::Real(0.8), Object::Real(0.0)]));
        raw_note.set(b"Name".to_vec(), Object::name("Comment"));
        let note_ref = doc.add(Object::Dict(raw_note));
        set_annots(&mut doc, p0, vec![Object::Ref(note_ref)]).expect("annots");

        let mut cache = AppearanceCache::default();
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("layer");
        assert!(!layer.needs_full_fallback);
        assert_eq!(layer.passes.len(), 1);
        assert!(!layer.passes[0].multiply);
        assert_eq!(cache.builds(), 1);
        assert_eq!(cache.hits(), 0);
        // Source document stays untouched.
        assert!(doc.get(note_ref).as_dict().and_then(|d| d.get(b"AP")).is_none());

        // Micro-PDF has synthesized /AP /N and fixed NOTE_SIZE icon rect.
        let micro = Document::open(Arc::clone(&layer.passes[0].pdf)).expect("micro opens");
        let mp = page_ref(&micro, 0).expect("page 0");
        let list = super::annots(&micro, mp);
        let ad = micro.resolve(&list[0]).as_dict().cloned().expect("annot dict");
        assert!(ad.get(b"AP").and_then(|a| micro.resolve(a).as_dict().and_then(|d| d.get(b"N").cloned())).is_some());
        let rect: Vec<f64> = ad.get(b"Rect").and_then(Object::as_array).expect("rect").iter().filter_map(Object::as_f64).collect();
        assert_eq!(rect, vec![10.0, 700.0 - NOTE_SIZE, 10.0 + NOTE_SIZE, 700.0]);

        // Second call hits the cache; invalidating forces a rebuild.
        let _ = build_page_comment_layer(&doc, p0, &mut cache).expect("layer 2");
        assert_eq!(cache.builds(), 1);
        assert_eq!(cache.hits(), 1);
        cache.invalidate(&[note_ref]);
        let _ = build_page_comment_layer(&doc, p0, &mut cache).expect("layer 3");
        assert_eq!(cache.builds(), 2);
        assert_eq!(cache.hits(), 1);
    }

    #[test]
    fn group_member_is_retained_and_irt_is_stripped_in_micro_pdf() {
        let (mut doc, p0) = single_page_doc();
        let note_idx = add_note(&mut doc, "primary");
        let primary_ref = super::annots(&doc, p0)[note_idx].as_ref().expect("primary");

        let form = form_with_bm(&mut doc, Object::name("Normal"));
        let mut ap = Dict::new();
        ap.set(b"N".to_vec(), Object::Ref(form));
        let mut member = Dict::new();
        member.set(b"Type".to_vec(), Object::name("Annot"));
        member.set(b"Subtype".to_vec(), Object::name("Square"));
        member.set(b"Rect".to_vec(), rect_arr(30.0, 30.0, 70.0, 70.0));
        member.set(b"IRT".to_vec(), Object::Ref(primary_ref));
        member.set(b"RT".to_vec(), Object::name("Group"));
        member.set(b"AP".to_vec(), Object::Dict(ap));
        let member_ref = doc.add(Object::Dict(member));
        let mut list = super::annots(&doc, p0);
        list.push(Object::Ref(member_ref));
        set_annots(&mut doc, p0, list).expect("set annots");

        let mut cache = AppearanceCache::default();
        let layer = build_page_comment_layer(&doc, p0, &mut cache).expect("layer");
        assert!(!layer.needs_full_fallback);
        assert_eq!(layer.passes.len(), 1);
        let micro = Document::open(Arc::clone(&layer.passes[0].pdf)).expect("micro");
        let mp = page_ref(&micro, 0).expect("page 0");
        let copied = super::annots(&micro, mp);
        assert_eq!(copied.len(), 2, "primary note and group member both retained");
        for entry in copied {
            let ad = micro.resolve(&entry).as_dict().cloned().expect("annot");
            assert!(!ad.contains(b"IRT"));
        }
    }
}
