//! Classification of what an edit, undo, redo, save, or shared-review sync changed, so the engine
//! and frontends can perform targeted per-page invalidation instead of whole-document rebuilds.

/// Pages (0-based) touched by an edit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TouchedPages {
    #[default]
    None,
    /// Sorted, deduplicated list of 0-based page indices.
    Pages(Vec<usize>),
    /// All pages or an unknown set of pages were affected.
    All,
}

impl TouchedPages {
    /// Normalize an arbitrary list of page indices into sorted, deduplicated [`TouchedPages`].
    pub fn from_pages(mut pages: Vec<usize>) -> Self {
        if pages.is_empty() {
            return Self::None;
        }
        pages.sort_unstable();
        pages.dedup();
        Self::Pages(pages)
    }

    /// Merge `other` into `self`, preserving sorted deduplicated page order.
    pub fn merge(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) | (_, Self::None) => {}
            (_, Self::All) => *self = Self::All,
            (Self::None, Self::Pages(pages)) => *self = Self::from_pages(pages.clone()),
            (Self::Pages(existing), Self::Pages(incoming)) => {
                existing.extend_from_slice(incoming);
                existing.sort_unstable();
                existing.dedup();
            }
        }
    }
}

/// Summary of what an operation changed on a [`crate::Document`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditImpact {
    pub touched: TouchedPages,
    pub base_visual_changed: bool,
    pub comment_visual_changed: bool,
    pub text_layer_changed: bool,
    pub structure_changed: bool,
    pub deleted_annotation: Option<(usize, usize)>,
}

impl EditImpact {
    /// Conservative impact: every page, base visuals, comment visuals, text layer, and structure.
    pub fn all() -> Self {
        Self {
            touched: TouchedPages::All,
            base_visual_changed: true,
            comment_visual_changed: true,
            text_layer_changed: true,
            structure_changed: true,
            deleted_annotation: None,
        }
    }

    /// No visual, text, or structural impact (e.g. metadata edit or incremental save).
    pub fn none() -> Self {
        Self::default()
    }

    /// Non-visual comment metadata edit (reply, status, checkmark, lock, popup, non-FreeText text).
    pub fn comment_non_visual(pages: Vec<usize>) -> Self {
        Self {
            touched: TouchedPages::from_pages(pages),
            base_visual_changed: false,
            comment_visual_changed: false,
            text_layer_changed: false,
            structure_changed: false,
            deleted_annotation: None,
        }
    }

    /// Visual comment edit affecting only the comment overlay on `pages`.
    pub fn comment_visual(pages: Vec<usize>, text_layer_changed: bool) -> Self {
        Self {
            touched: TouchedPages::from_pages(pages),
            base_visual_changed: false,
            comment_visual_changed: true,
            text_layer_changed,
            structure_changed: false,
            deleted_annotation: None,
        }
    }

    /// Base page content edit on `pages` (leaving comment annotations and document structure alone).
    pub fn content_pages(pages: Vec<usize>) -> Self {
        Self {
            touched: TouchedPages::from_pages(pages),
            base_visual_changed: true,
            comment_visual_changed: false,
            text_layer_changed: true,
            structure_changed: false,
            deleted_annotation: None,
        }
    }

    /// Whether this impact records no change at all.
    fn is_empty(&self) -> bool {
        *self == Self::none()
    }

    /// Combine `other` into `self`: merges touched pages (sorted unique), ORs all booleans, and
    /// clears `deleted_annotation` whenever two non-empty edits are merged.
    pub fn merge(&mut self, other: &EditImpact) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        self.touched.merge(&other.touched);
        self.base_visual_changed |= other.base_visual_changed;
        self.comment_visual_changed |= other.comment_visual_changed;
        self.text_layer_changed |= other.text_layer_changed;
        self.structure_changed |= other.structure_changed;
        self.deleted_annotation = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{EditImpact, TouchedPages};

    #[test]
    fn touched_pages_normalizes_and_merges_in_sorted_unique_order() {
        assert_eq!(TouchedPages::from_pages(vec![]), TouchedPages::None);
        let mut a = TouchedPages::from_pages(vec![5, 2, 5, 1]);
        assert_eq!(a, TouchedPages::Pages(vec![1, 2, 5]));
        a.merge(&TouchedPages::from_pages(vec![3, 2, 0]));
        assert_eq!(a, TouchedPages::Pages(vec![0, 1, 2, 3, 5]));
        a.merge(&TouchedPages::None);
        assert_eq!(a, TouchedPages::Pages(vec![0, 1, 2, 3, 5]));
        a.merge(&TouchedPages::All);
        assert_eq!(a, TouchedPages::All);
        a.merge(&TouchedPages::Pages(vec![9]));
        assert_eq!(a, TouchedPages::All);
    }

    #[test]
    fn edit_impact_merge_preserves_single_delete_and_clears_on_multi_edit() {
        let mut delete = EditImpact::comment_visual(vec![4], false);
        delete.deleted_annotation = Some((4, 2));

        let mut from_none = EditImpact::none();
        from_none.merge(&delete);
        assert_eq!(from_none, delete);

        let mut merged = delete.clone();
        merged.merge(&EditImpact::comment_non_visual(vec![1, 4]));
        assert_eq!(merged.touched, TouchedPages::Pages(vec![1, 4]));
        assert!(merged.comment_visual_changed);
        assert!(!merged.base_visual_changed);
        assert!(!merged.text_layer_changed);
        assert_eq!(merged.deleted_annotation, None);
    }
}
