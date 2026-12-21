//! The Select tool on the page view: the framework's text selection, and the pick of a picture under a click.

use craft::behavior::{CancelReason, Cursor, CursorIcon};
use craft::pages::ui::{PageTexts, PlacedPage, TextSelectState, TextSelectTool, TextSelection};
use craft::ui::canvas::{CanvasTool, HandTool, ToolAction, ToolClaims, ToolContext, ToolKey, ToolPath, ToolPointer};
use craft::ui::primitives::Draw;
use egui::Pos2;
use pdfcraft_render::DocInfo;

use crate::canvas::PageXform;
use crate::canvas::image_pick::PickedImage;

/// What a press on the page sets or lets go: the click whose picture is still being looked for, the picture found,
/// and the selection whose action bar Copy closed.
pub(crate) struct PickSlots<'a> {
    pending: &'a mut Option<(usize, [f64; 2], u64)>,
    picked: &'a mut Option<PickedImage>,
    dismissed: &'a mut Option<TextSelection>,
}

impl<'a> PickSlots<'a> {
    /// The slots over the view's `pending_pick`, `picked_image` and `actions_dismissed`.
    pub(crate) fn new(
        pending: &'a mut Option<(usize, [f64; 2], u64)>,
        picked: &'a mut Option<PickedImage>,
        dismissed: &'a mut Option<TextSelection>,
    ) -> Self {
        Self { pending, picked, dismissed }
    }

    fn let_go(&mut self) {
        *self.picked = None;
        *self.pending = None;
    }

    fn held(&self) -> bool {
        self.picked.is_some() || self.pending.is_some()
    }
}

/// Acrobat's Select tool: [`TextSelectTool`] for the text, plus the picture a click picks (a press nobody's part took
/// reaches the tool). Built per pass over the disjoint fields of the view, so the text layers can be borrowed beside it.
///
/// The pick is set by the press and let go by the first `drag` (the host calls it only past the click distance), so a
/// click keeps it and a drag, a double click and Escape drop it, with nothing carried from one pass to the next in the
/// tool.
pub(crate) struct PageSelectTool<'a> {
    text: TextSelectTool<'a>,
    info: &'a DocInfo,
    picks: PickSlots<'a>,
    xforms: &'a [(usize, PageXform)],
    generation: u64,
    /// Cap multi-click selection at a word (double-click): markup tools mark a double-clicked word
    /// without letting further rapid clicks widen to line/page selections.
    cap_clicks: bool,
    /// Whether `drag` ran in the active gesture: a plain single click without a drag clears the
    /// single-glyph press anchor on release, as production's text selection did.
    dragged: &'a mut bool,
    column: bool,
}

impl<'a> PageSelectTool<'a> {
    /// The tool over the placed `pages` and their `xforms` (the pages as the view shows them), reading text from
    /// `texts`, keeping its gesture in `text`; `generation` is the document's edit generation, which a pick carries.
    // PLAN: the decisions give no `info`; the view-to-user mapping of the pick needs it (pdf-canvas-w9's arm passes it,
    // and the two pick fields as `PickSlots::new(&mut pending_pick, &mut picked_image)`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        pages: &'a [PlacedPage],
        texts: &'a dyn PageTexts,
        text: &'a mut TextSelectState,
        info: &'a DocInfo,
        picks: PickSlots<'a>,
        xforms: &'a [(usize, PageXform)],
        generation: u64,
        dragged: &'a mut bool,
    ) -> Self {
        Self { text: TextSelectTool::new(pages, texts, text), info, picks, xforms, generation, cap_clicks: false, dragged, column: false }
    }

    /// The Column Select tool is active.
    pub(crate) fn column(mut self, on: bool) -> Self {
        self.text = self.text.column(on);
        self.column = on;
        self
    }

    /// Markup and redaction tools cap rapid multi-clicks at a word (clicks > 2 act as a single click).
    pub(crate) fn cap_clicks(mut self, on: bool) -> Self {
        self.cap_clicks = on;
        self
    }

    /// A press asks for the picture under it, unless it is a double click or more, which select text.
    fn pick(&mut self, pointer: &ToolPointer) {
        self.picks.let_go();
        if pointer.clicks >= 2 {
            return;
        }
        let Some((page, xf)) = self.xforms.iter().find(|(_, xf)| xf.rect.contains(pointer.pos)) else { return };
        let Some(info_page) = self.info.pages.get(*page) else { return };
        let (vx, vy) = xf.screen_to_view(pointer.pos);
        let u = info_page.view_to_user(vx, vy);
        *self.picks.pending = Some((*page, [f64::from(u[0]), f64::from(u[1])], self.generation));
    }
}

impl CanvasTool for PageSelectTool<'_> {
    fn cursor(&self, cx: &ToolContext<'_>) -> Cursor {
        self.text.cursor(cx)
    }

    fn press(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) -> ToolAction {
        // A drag replaces the selection without passing through none, so a re-drag over words whose bar Copy closed
        // would keep the bar hidden.
        *self.picks.dismissed = None;
        *self.dragged = false;
        let capped = if self.cap_clicks && pointer.clicks > 2 { pointer.clicks(1) } else { *pointer };
        let action = self.text.press(&capped, cx);
        self.pick(&capped);
        if action == ToolAction::Done && self.picks.pending.is_some() { ToolAction::Claimed } else { action }
    }

    fn drag(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) {
        *self.dragged = true;
        self.picks.let_go();
        self.text.drag(pointer, cx);
    }

    fn release(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) {
        let clicks = if self.cap_clicks && pointer.clicks > 2 { 1 } else { pointer.clicks };
        self.text.release(pointer, cx);
        if !*self.dragged && clicks < 2 && !pointer.mods.shift {
            self.text.key(&ToolKey::Cancel, cx);
        }
        *self.dragged = false;
    }

    fn cancel(&mut self, reason: CancelReason, cx: &mut ToolContext<'_>) {
        *self.dragged = false;
        self.picks.let_go();
        self.text.cancel(reason, cx);
    }

    /// Escape lets go of the picked picture, or of a click whose picture is not known yet, before it clears the text; clearing the text takes it.
    fn key(&mut self, key: &ToolKey, cx: &mut ToolContext<'_>) -> bool {
        if matches!(key, ToolKey::Cancel) && self.picks.held() {
            self.picks.let_go();
            return true;
        }
        // Esc clears a text selection (Select All too) and counts as taken, so full screen stays until the next Esc
        // (#5302, L-318): the text tool answers true only when it had a selection to clear.
        self.text.key(key, cx)
    }

    fn paint(&self, draw: &Draw<'_>, cx: &ToolContext<'_>) {
        self.text.paint(draw, cx);
    }

    fn command_form(&self) -> ToolPath {
        self.text.command_form()
    }
}

/// Active gesture of [`AutoPointerTool`], stored on the page session across passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AutoPointerGesture {
    #[default]
    Idle,
    /// Selecting text over text (or Alt-dragging a column selection).
    Select,
    /// Panning the document over blank space.
    Hand { dragged: bool },
}

/// Automatic Hand / Select tool: behaves like [`PageSelectTool`] over text (and when Alt is held
/// for column selection), and like [`HandTool`] over blank space.
pub(crate) struct AutoPointerTool<'a> {
    select: PageSelectTool<'a>,
    hand: &'a mut HandTool,
    gesture: &'a mut AutoPointerGesture,
    over_text: Box<dyn Fn(Pos2) -> bool + 'a>,
}

impl<'a> AutoPointerTool<'a> {
    pub(crate) fn new(
        select: PageSelectTool<'a>,
        hand: &'a mut HandTool,
        gesture: &'a mut AutoPointerGesture,
        over_text: impl Fn(Pos2) -> bool + 'a,
    ) -> Self {
        Self { select, hand, gesture, over_text: Box::new(over_text) }
    }
}

impl CanvasTool for AutoPointerTool<'_> {
    fn each_pass(&mut self, cx: &mut ToolContext<'_>) {
        self.hand.each_pass(cx);
        self.select.each_pass(cx);
    }

    fn cursor(&self, cx: &ToolContext<'_>) -> Cursor {
        match *self.gesture {
            AutoPointerGesture::Hand { .. } => self.hand.cursor(cx),
            AutoPointerGesture::Select => self.select.cursor(cx),
            AutoPointerGesture::Idle => {
                if cx.mods.alt {
                    self.select.cursor(cx)
                } else if cx.pointer.is_some_and(|p| (self.over_text)(p.pos)) {
                    Cursor::System(CursorIcon::Text)
                } else {
                    self.hand.cursor(cx)
                }
            }
        }
    }

    fn press(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) -> ToolAction {
        if pointer.mods.alt || (self.over_text)(pointer.pos) {
            *self.gesture = AutoPointerGesture::Select;
            let action = self.select.press(pointer, cx);
            if action != ToolAction::Claimed {
                *self.gesture = AutoPointerGesture::Idle;
            }
            action
        } else {
            *self.gesture = AutoPointerGesture::Hand { dragged: false };
            self.hand.press(pointer, cx)
        }
    }

    fn drag(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) {
        match *self.gesture {
            AutoPointerGesture::Select => self.select.drag(pointer, cx),
            AutoPointerGesture::Hand { ref mut dragged } => {
                *dragged = true;
                self.hand.drag(pointer, cx);
            }
            AutoPointerGesture::Idle => {}
        }
    }

    fn release(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) {
        match std::mem::take(self.gesture) {
            AutoPointerGesture::Select => self.select.release(pointer, cx),
            AutoPointerGesture::Hand { dragged } => {
                self.hand.release(pointer, cx);
                if !dragged {
                    // A plain click on blank space clears any active text selection or picked image.
                    let _ = self.select.key(&ToolKey::Cancel, cx);
                }
            }
            AutoPointerGesture::Idle => {}
        }
    }

    fn hover(&mut self, pointer: &ToolPointer, cx: &mut ToolContext<'_>) {
        self.select.hover(pointer, cx);
        self.hand.hover(pointer, cx);
    }

    fn cancel(&mut self, reason: CancelReason, cx: &mut ToolContext<'_>) {
        match std::mem::take(self.gesture) {
            AutoPointerGesture::Select => self.select.cancel(reason, cx),
            AutoPointerGesture::Hand { .. } => self.hand.cancel(reason, cx),
            AutoPointerGesture::Idle => {}
        }
    }

    fn claims(&self) -> ToolClaims {
        match *self.gesture {
            AutoPointerGesture::Hand { .. } => self.hand.claims(),
            _ => self.select.claims(),
        }
    }

    fn key(&mut self, key: &ToolKey, cx: &mut ToolContext<'_>) -> bool {
        let _ = self.hand.key(key, cx);
        self.select.key(key, cx)
    }

    fn paint(&self, draw: &Draw<'_>, cx: &ToolContext<'_>) {
        self.select.paint(draw, cx);
        self.hand.paint(draw, cx);
    }

    fn autoscrolls(&self) -> bool {
        !matches!(*self.gesture, AutoPointerGesture::Hand { .. })
    }

    fn command_form(&self) -> ToolPath {
        self.select.command_form()
    }
}
