//! The app's command catalog and its per-frame state: one [`CommandDef`] for every registry command and
//! menu-only id, and one [`CommandState`] row per command, so the menus, the palette and the shortcuts read one
//! enabled, checked and hint rule.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::sync::OnceLock;

use craft::keymap::{Key, Mods};
use craft::menu::Chord;
use craft::ui::runtime::commands::{
    AppCatalog, Binding, CommandDef, CommandDefError, CommandGate, CommandInput, CommandKind, CommandRef, CommandSet, CommandState, CommandStates,
    ModalRule, QuitCommand, Scope,
};
use pdfcraft_engine::commands::{self as engine, CommandSpec};

use crate::menus::{self, CUT, DELETE, DOCUMENT, EXTRA, NO_RECENT, PANEL, PANELS, PASTE, QUIT, SELECT_ALL};
use crate::{Mode, PdfCraftApp, QuickTool};
use craft::pages::PageDisplay;
use craft::theme::ModeChoice;

/// Commands only the catalog knows: id, English label and icon. Their handlers are the board's.
pub(crate) const CATALOG_ONLY: &[(&str, &str, &str)] = &[
    ("app.theme", "Switch theme", "moon"),
    ("home.unpin_tool", "Unpin tool", "pin-off"),
    ("form.calculation_order.back", "Back to Prepare a form", "chevron_left"),
    // Labels distinct from the Combine grid's Expand and Collapse, which can show beside them.
    ("tools.expand", "Expand all tools", "maximize_2"),
    ("tools.collapse", "Collapse all tools", "minimize-2"),
    ("tools.all", "Back to all tools", "layout_grid"),
    // The rail's button names the side it moves the rail to.
    ("view.rail.left", "Dock navigation rail on Left", "panel-left"),
    ("view.rail.right", "Dock navigation rail on Right", "panel-right"),
    // The view controls (page number, page stepping, zoom, page display) in a bar above the document, or back in the rail.
    ("view.rail.top", "Show navigation controls at the Top", "rows-3"),
    ("view.rail.in_rail", "Show navigation controls in the Rail", "panel-right"),
    ("view.fit_toggle", "Toggle fit", "scan"),
    ("bookmark.paste", "Paste bookmarks", "clipboard-paste"),
    ("bookmark.follow_page", "Follow current page", "sampler"),
    ("bookmark.expand_all", "Expand all bookmarks", "chevrons-down"),
    ("bookmark.collapse_all", "Collapse all bookmarks", "chevrons-up"),
    ("bookmark.expand_level", "Expand top-level bookmarks", "chevron_down"),
    ("layers.reset_visibility", "Reset to Initial Visibility", "layers"),
    (PANEL, "Side panel", "panel-right"),
    (DOCUMENT, "Switch to document", "file"),
    ("tool.group", "Tool group", "wrench"),
];

/// Commands whose chords and rows are the framework's clipboard commands.
const FRAMEWORK_EDIT: &[&str] = &["edit.copy", "edit.paste"];

static CATALOG_WIN: OnceLock<Option<AppCatalog>> = OnceLock::new();
static CATALOG_MAC: OnceLock<Option<AppCatalog>> = OnceLock::new();
static CATALOG_OTHER: OnceLock<Option<AppCatalog>> = OnceLock::new();

/// What a command is to the keymap: a toggle or a radio choice for the ones that carry a checked state.
fn kind_of(id: &str) -> CommandKind {
    match id {
        "view.layout.single" | "view.layout.two_up" => CommandKind::Radio { group: Some("layout".into()) },
        "view.theme.system" | "view.theme.light" | "view.theme.dark" => CommandKind::Radio { group: Some("theme".into()) },
        id if menus::is_panel_command(id) => CommandKind::Radio { group: Some("panel".into()) },
        "view.continuous"
        | "view.page_gaps"
        | "view.layout.cover"
        | "view.full_screen"
        | "view.full_screen_with_menu_bar"
        | "view.read_mode"
        | "view.side_panel"
        | "view.tools_pane"
        | "view.split"
        | "view.rulers"
        | "view.watermarks"
        | "bookmark.follow_page" => CommandKind::Toggle,
        _ => CommandKind::Command,
    }
}

/// The catalog's rows, for the chords of macOS (`mac`), of Windows (`windows`) or of the other platforms. A row an earlier one already
/// has the id of is left out, so the catalog never refuses two defs of one id.
pub(crate) fn catalog(mac: bool, windows: bool) -> Result<AppCatalog, CommandDefError> {
    let mut defs: Vec<CommandDef> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |def: CommandDef, chords: Vec<Chord>| {
        if !seen.insert(def.command.id.clone()) {
            return;
        }
        let def = if def.kind == CommandKind::Command {
            let kind = kind_of(&def.command.id);
            def.with_kind(kind)
        } else {
            def
        };
        defs.push(chords.into_iter().fold(def, |def, chord| def.with_default(Binding::new(chord))));
    };
    for spec in engine::COMMANDS.iter().filter(|s| !FRAMEWORK_EDIT.contains(&s.id)) {
        let mut def = CommandDef::new(CommandRef::new(spec.id), spec.label, Scope::app());
        if !spec.icon.is_empty() {
            def = def.with_icon(spec.icon);
        }
        let mut chords: Vec<Chord> = spec.shortcut_for(mac).and_then(menus::chord).into_iter().collect();
        chords.extend(second_chords(spec.id));
        push(def, chords);
    }
    for (id, label, shortcut) in EXTRA.iter().filter(|(id, ..)| !FRAMEWORK_EDIT.contains(id)) {
        push(
            CommandDef::new(CommandRef::new(*id), *label, Scope::app()),
            menus::extra_shortcut(id, *shortcut, windows).and_then(menus::chord).into_iter().collect(),
        );
    }
    for (id, label, icon) in CATALOG_ONLY {
        let mut def = CommandDef::new(CommandRef::new(*id), *label, Scope::app()).with_icon(*icon);
        if *id == DOCUMENT {
            // Window ▸ switching tabs stays available under the full-screen prompt (gated still blocks it under other modals).
            def = def.with_modal(ModalRule::Always);
        }
        push(def, Vec::new());
    }
    for (_, name, label) in PANELS {
        push(CommandDef::new(menus::panel_command(name), *label, Scope::app()), Vec::new());
    }
    // The platform catalogs have different bindings, so switching between them rebuilds the keymap.
    let catalog = AppCatalog::new(defs, u64::from(mac) | (u64::from(windows) << 1))?;
    // The framework's Quit defaults to Cmd+Q (Ctrl+Q off macOS). Linux and macOS bind Quit to app.quit, which beats that
    // default; Windows' Exit has no shortcut (#9227), so nothing would, and Ctrl+Q would ask to close the window.
    Ok(if windows { catalog.replace_defaults(QuitCommand::Quit.id(), Vec::new()) } else { catalog })
}

/// The chords a registry command takes beside its own shortcut: Alt+← / Alt+→ (⌥ on macOS) go back and forward
/// through the view history, as in Acrobat and browsers (#3632), and ⌘Page Up / ⌘Page Down turn a page as ⌘← / ⌘→ do.
fn second_chords(id: &str) -> Vec<Chord> {
    let alt = Mods { alt: true, ..Mods::default() };
    let cmd = Mods { cmd: true, ..Mods::default() };
    match id {
        "view.previous_view" => vec![Chord::new(alt, Key::Left)],
        "view.next_view" => vec![Chord::new(alt, Key::Right)],
        "view.previous_page" => vec![Chord::new(cmd, Key::PageUp)],
        "view.next_page" => vec![Chord::new(cmd, Key::PageDown)],
        _ => Vec::new(),
    }
}

/// The catalog for this platform's chords, built once.
pub(crate) fn shared_catalog(mac: bool, windows: bool) -> Option<AppCatalog> {
    let cell = if mac {
        &CATALOG_MAC
    } else if windows {
        &CATALOG_WIN
    } else {
        &CATALOG_OTHER
    };
    cell.get_or_init(|| catalog(mac, windows).ok()).clone()
}

/// Snapshot of every app, view, document and context input read by [`command_input`].
///
/// While this key matches the previous frame's key (and no refresh was forced), [`command_input`]
/// reuses [`PdfCraftApp::command_states`] directly instead of rebuilding every [`CommandRef`] row
/// and evaluating every command's enabled, checked and hint rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommandStateKey {
    app_flags: u32,
    view_flags: u32,
    doc_flags: u32,
    active_doc: Option<pdfcraft_engine::DocId>,
    edit_generation: u64,
    content_generation: u64,
    reload_generation: u64,
    doc_name_hash: u64,
    annotations_len: usize,
    page_count: usize,
    recent_len: usize,
    views_len: usize,
    display: Option<PageDisplay>,
    quick_tool: QuickTool,
    screen_mode: craft::ui::shell::ScreenMode,
    mode: Mode,
    right_panel: Option<crate::RightPanel>,
    theme_preference: ModeChoice,
    lang_code: &'static str,
}

fn pack_flags(bits: &[bool]) -> u32 {
    bits.iter().enumerate().fold(0u32, |acc, (i, &bit)| acc | (u32::from(bit) << i))
}

fn hash_str(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

fn view_flags(app: &PdfCraftApp, view: Option<&crate::DocView>, is_preparing: bool) -> u32 {
    let Some(v) = view else { return 0 };
    let has_comment_selected = v.session.comments.primary().is_some();
    // Avoid scanning or materialising `whole_text()` when Select All already short-circuits Copy
    // and no text selection is active.
    let (has_selected_text, selection_waits_for_text) = if !v.session.all_text && v.session.text.selection.is_some() {
        (v.selected_text().is_some_and(|t| !t.is_empty()), v.selection_waits_for_text().is_some())
    } else if v.session.all_text && is_preparing && has_comment_selected {
        (v.selected_text().is_some_and(|t| !t.is_empty()), false)
    } else {
        (v.session.all_text, false)
    };
    pack_flags(&[
        v.organize,
        v.view.continuous,
        v.view.page_gaps,
        v.view.cover,
        v.session.picked_image.is_some(),
        v.session.image_selection.is_some(),
        v.session.prepare.selected.is_some(),
        has_comment_selected,
        v.session.objects.count() > 0,
        v.session.all_text,
        has_selected_text,
        selection_waits_for_text,
        !v.back.is_empty(),
        !v.forward.is_empty(),
        app.page_typing_unapplied(),
        app.open_box_can_redo(),
    ])
}

fn doc_flags(doc: Option<&pdfcraft_engine::Document>) -> u32 {
    let Some(d) = doc else { return 0 };
    pack_flags(&[
        true,
        d.allows_assembly(),
        d.allows_page_extraction(),
        d.allows_modification(),
        d.allows_annotation(),
        d.allows_copying(),
        d.allows_printing(),
        d.allows_form_filling(),
        d.allows_security_change(),
        d.can_unlock(),
        d.security_summary().is_some(),
        d.can_undo().is_some(),
        d.can_redo().is_some(),
        !d.form.is_empty(),
        d.xfa.is_some(),
        !d.info.annotations.is_empty(),
        !d.info.outline.is_empty(),
        !d.info.fields.is_empty(),
        !d.info.layers.is_empty(),
        !d.info.attachments.is_empty(),
        d.is_signed(),
        d.shared_review().is_some(),
        d.comments_hidden(),
        d.watermarks_hidden(),
        d.dirty,
    ])
}

impl CommandStateKey {
    fn of(app: &PdfCraftApp, ctx: &egui::Context, gated: bool, mac: bool, windows: bool) -> Self {
        let view = app.active.and_then(|i| app.views.get(i));
        let active_doc = app.active_ids().map(|(_, id)| id);
        let doc = active_doc.and_then(|id| app.session.get(id));
        let is_preparing = app.is_preparing();
        let app_flags = pack_flags(&[
            gated,
            mac,
            windows,
            menus::text_editing(ctx),
            is_preparing,
            app.active.is_some(),
            view.is_some(),
            app.combine_showing(),
            !app.combine_draft.is_empty(),
            app.combine_can_undo(true),
            app.combine_can_undo(false),
            app.object_clipboard.is_some(),
            app.page_clipboard.is_some(),
            app.comment_clipboard.is_some(),
            app.show_rulers,
            app.bookmarks_follow,
            app.left_open(),
            app.panes.split.is_some(),
        ]);
        Self {
            app_flags,
            view_flags: view_flags(app, view, is_preparing),
            doc_flags: doc_flags(doc),
            active_doc,
            edit_generation: doc.map_or(0, pdfcraft_engine::Document::edit_generation),
            content_generation: doc.map_or(0, pdfcraft_engine::Document::content_generation),
            reload_generation: doc.map_or(0, pdfcraft_engine::Document::reload_generation),
            doc_name_hash: doc.map_or(0, |d| hash_str(&d.name)),
            annotations_len: doc.map_or(0, |d| d.info.annotations.len()),
            page_count: doc.map_or(0, |d| d.info.pages.len()),
            recent_len: app.recent.len(),
            views_len: app.views.len(),
            display: view.map(|v| v.view.display),
            quick_tool: app.quick_tool,
            screen_mode: app.screen_mode,
            mode: app.mode,
            right_panel: app.right(),
            theme_preference: app.theme_preference,
            lang_code: crate::i18n::current().code(),
        }
    }
}

/// The command state for this frame: the gate, the catalog and a state row for every command. The rows go into the
/// app's tracked states (`PdfCraftApp::command_states`) only when one changed, so the runtime reads them again only then.
pub(crate) fn command_input(app: &mut PdfCraftApp, ctx: &egui::Context, force_refresh: bool) -> CommandInput {
    // The dialogs and prompts `modal_open` counts gate every command. The palette doesn't: it lists and runs the
    // commands as the window under it has them, closing before the pick runs, and its modal layer keeps the keys from
    // them while it is open.
    let gated = app.modal_open();
    // Edit ▸ Paste asks the platform for the clipboard in the pass the row is picked, as production's menu did, and
    // reaches the app with what it holds, as ⌘V does. Organize pastes its own picked pages and Prepare Form its own
    // fields, at once, as `run_fired` sends them.
    let organize = app.active.and_then(|i| app.views.get(i)).is_some_and(|v| v.organize);
    let reads_clipboard = !organize && !app.is_preparing();
    let mac = super::mac_shortcuts(ctx);
    let windows = super::windows_shortcuts(ctx);
    let mut input = CommandInput::new().gate(CommandGate::new(gated, |gated, _| !*gated)).paste_reads_clipboard(reads_clipboard);
    if let Some(catalog) = shared_catalog(mac, windows) {
        input = input.catalog(catalog);
    }
    let key = CommandStateKey::of(app, ctx, gated, mac, windows);
    if !force_refresh && app.command_state_key == Some(key) {
        return input.states(&app.command_states);
    }
    let states = build_states(app, ctx, gated);
    if *app.command_states != states {
        *app.command_states = states;
    }
    app.command_state_key = Some(key);
    input.states(&app.command_states)
}

fn build_states(app: &PdfCraftApp, ctx: &egui::Context, gated: bool) -> CommandStates {
    let mut commands: Vec<CommandRef> = engine::COMMANDS.iter().map(|s| CommandRef::new(s.id)).collect();
    commands.extend(EXTRA.iter().map(|(id, ..)| CommandRef::new(*id)));
    commands.extend((0..app.recent.len()).map(|index| CommandRef::with_params("file.open_recent", serde_json::json!({ "index": index }))));
    commands.extend((0..app.views.len()).map(|index| CommandRef::with_params(DOCUMENT, serde_json::json!({ "index": index }))));
    commands.extend(PANELS.iter().map(|(_, name, _)| menus::panel_command(name)));
    commands.push(CommandRef::new("bookmark.follow_page"));
    let mut states = CommandStates::new();
    for command in commands {
        let state = state_of(app, ctx, &command, gated);
        states.set(command, state);
    }
    states
}

fn state_of(app: &PdfCraftApp, ctx: &egui::Context, command: &CommandRef, gated: bool) -> CommandState {
    let enabled = enabled(app, ctx, command);
    // L-72: on a control whose label shows whole, the tooltip is the hint alone (with the chord), as production's.
    let mut state = CommandState::new().enabled(enabled).hint_alone(true);
    if let Some(checked) = checked(app, command) {
        state = state.checked(checked);
    }
    if !enabled
        && !gated
        && let Some(spec) = engine::command(&command.id)
    {
        state = state.hint(app.disabled_reason(spec));
    }
    if menus::is_panel_command(&command.id)
        && let Some(hint) = menus::panel(command).and_then(|panel| content_hint(app, panel))
    {
        state = state.marked(true).hint(tl!(hint));
    }
    state
}

/// The meaning of the content dot on a closed panel in the active document.
fn content_hint(app: &PdfCraftApp, panel: crate::RightPanel) -> Option<&'static str> {
    use crate::RightPanel;
    let (_, id) = app.active_ids()?;
    let doc = app.session.get(id)?;
    match panel {
        RightPanel::Comments if doc.info.annotations.iter().any(|a| a.is_comment()) => Some("Has comments"),
        RightPanel::Bookmarks if !doc.info.outline.is_empty() => Some("Has bookmarks"),
        RightPanel::Fields if !doc.info.fields.is_empty() => Some("Has form fields"),
        RightPanel::Layers if !doc.info.layers.is_empty() => Some("Has layers"),
        RightPanel::Attachments if !doc.info.attachments.is_empty() => Some("Has attachments"),
        RightPanel::Signatures if doc.is_signed() => Some("Signed"),
        _ => None,
    }
}

/// Whether a command can run now.
fn enabled(app: &PdfCraftApp, ctx: &egui::Context, command: &CommandRef) -> bool {
    let view = app.active.and_then(|i| app.views.get(i));
    let organize = view.is_some_and(|v| v.organize);
    let has_doc = view.is_some();
    let enabled_id = |id: &str| engine::command(id).is_some_and(|s: &CommandSpec| app.command_enabled(s));
    let index = menus::param_index(command);
    // Edit rows stay on while a text field has the keyboard.
    let text = menus::text_editing(ctx) && matches!(command.id.as_str(), "edit.undo" | "edit.redo" | "edit.copy" | CUT | PASTE | SELECT_ALL);
    // Objects selected together in Edit a PDF are what Copy and Cut take, and Paste brings back
    // objects copied there.
    let edit_objects = app.quick_tool == QuickTool::EditText && !organize;
    let doc = app.active_ids().and_then(|(_, id)| app.session.get(id));
    text || match command.id.as_str() {
        QUIT => true,
        NO_RECENT => false,
        "help.check_updates" => app.updates_enabled,
        "file.open_recent" => index.is_none_or(|i| i < app.recent.len()),
        "file.clear_recent" => !app.recent.is_empty(),
        DOCUMENT => index.is_some_and(|i| i < app.views.len()),
        // macOS ⌘W closes the window when no document is open (#869).
        "file.close" if !has_doc && super::mac_shortcuts(ctx) && !cfg!(target_arch = "wasm32") => true,
        "edit.copy" if organize => enabled_id("page.copy"),
        "edit.copy" if view.is_some_and(|v| v.session.picked_image.is_some()) => doc.is_some_and(|d| d.allows_copying()),
        // Copy takes the fields selected while preparing a form.
        "edit.copy" if app.is_preparing() && view.is_some_and(|v| v.session.prepare.selected.is_some()) => true,
        "edit.copy"
            if app.is_preparing()
                && view.is_some_and(|v| v.session.comments.primary().is_some() && v.selected_text().is_none_or(|t| t.is_empty())) =>
        {
            false
        }
        "edit.copy" | CUT if edit_objects && view.is_some_and(|v| v.session.image_selection.is_some()) => {
            doc.is_some_and(|d| d.allows_copying() && (command.id != CUT || d.allows_modification()))
        }
        "edit.copy" | CUT if edit_objects && view.is_some_and(|v| v.session.objects.count() > 0) => {
            doc.is_some_and(|d| d.allows_copying() && (command.id != CUT || d.allows_modification()))
        }
        PASTE if edit_objects && app.object_clipboard.is_some() => doc.is_some_and(pdfcraft_engine::Document::allows_modification),
        CUT => organize && enabled_id("page.cut"),
        PASTE if organize => app.page_clipboard.is_some() && enabled_id("page.paste"),
        // On the pages Paste takes what the clipboard holds (a picture, comments), which only the paste itself reads:
        // ⌘V and the platform's delivered paste are this command.
        PASTE => has_doc,
        SELECT_ALL | DELETE => has_doc || app.combine_showing() && !app.combine_draft.is_empty(),
        "bookmark.follow_page" => doc.is_some_and(|d| !d.info.outline.is_empty()),
        id if id.starts_with("view.zoom.") || id.starts_with("view.rotate.") => has_doc,
        id if menus::is_panel_command(id) => menus::panel(command).is_some(),
        id => enabled_id(id),
    }
}

/// The checked or selected state of a toggle or radio command; `None` for any other.
fn checked(app: &PdfCraftApp, command: &CommandRef) -> Option<bool> {
    let view = app.active.and_then(|i| app.views.get(i)).map(|v| &v.view);
    Some(match command.id.as_str() {
        "view.layout.single" => view.is_some_and(|v| v.display == PageDisplay::Single),
        "view.layout.two_up" => view.is_some_and(|v| v.display == PageDisplay::TwoUp),
        "view.continuous" => view.is_some_and(|v| v.continuous),
        "view.page_gaps" => view.is_some_and(|v| v.page_gaps),
        "view.layout.cover" => view.is_some_and(|v| v.cover),
        "view.full_screen" => app.full_screen(),
        "view.full_screen_with_menu_bar" => app.screen_mode == craft::ui::shell::ScreenMode::FullScreenWithMenuBar,
        "view.read_mode" => app.mode == Mode::Read,
        "view.rulers" => app.show_rulers,
        "view.watermarks" => app.active_ids().and_then(|(_, id)| app.session.get(id)).is_some_and(|d| !d.watermarks_hidden()),
        "bookmark.follow_page" => app.bookmarks_follow,
        "view.side_panel" => app.right().is_some(),
        "view.tools_pane" => app.left_open(),
        "view.split" => app.panes.split.is_some(),
        "view.theme.system" => app.theme_preference == ModeChoice::System,
        "view.theme.light" => app.theme_preference == ModeChoice::Light,
        "view.theme.dark" => app.theme_preference == ModeChoice::Dark,
        id if menus::is_panel_command(id) => {
            menus::panel(command).is_some_and(|p| crate::side_panels::panel_is_front(&app.dock, crate::side_panels::PanelId::from(p)))
        }
        _ => return None,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{Mode, ModeChoice, PageDisplay, PdfCraftApp, QuickTool, build_states, command_input};

    fn assert_cached_matches_fresh(app: &mut PdfCraftApp, ctx: &egui::Context) {
        let _ = command_input(app, ctx, false);
        let fresh = build_states(app, ctx, app.modal_open());
        assert!(*app.command_states == fresh, "cached command states must match freshly built states");
    }

    #[test]
    fn command_state_cache_hits_on_steady_state_and_refreshes_on_state_changes() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        PdfCraftApp::install_runtime(&ctx);
        crate::i18n::set_current(crate::i18n::Lang::EN);

        assert!(app.command_state_key.is_none());
        assert_cached_matches_fresh(&mut app, &ctx);
        let initial_key = app.command_state_key;
        assert!(initial_key.is_some());

        // Steady-state repeat call keeps the exact same key and cached states.
        assert_cached_matches_fresh(&mut app, &ctx);
        assert_eq!(app.command_state_key, initial_key);

        // Opening a document invalidates the key and updates states.
        app.create_blank();
        assert_cached_matches_fresh(&mut app, &ctx);
        let with_doc_key = app.command_state_key;
        assert_ne!(with_doc_key, initial_key);

        // Scrolling/zoom changes without command-relevant changes keep hitting the cache.
        if let Some(view) = app.views.first_mut() {
            view.view.zoom = 1.5;
        }
        assert_cached_matches_fresh(&mut app, &ctx);
        assert_eq!(app.command_state_key, with_doc_key);

        // Document edit (undo becomes enabled) refreshes the cache.
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert_cached_matches_fresh(&mut app, &ctx);
        let after_edit_key = app.command_state_key;
        assert_ne!(after_edit_key, with_doc_key);

        // View layout, mode, rulers, theme, quick tool, and modal changes all refresh.
        if let Some(view) = app.views.first_mut() {
            view.view.display = PageDisplay::TwoUp;
            view.view.continuous = false;
        }
        assert_cached_matches_fresh(&mut app, &ctx);
        app.show_rulers = !app.show_rulers;
        assert_cached_matches_fresh(&mut app, &ctx);
        app.mode = Mode::Read;
        assert_cached_matches_fresh(&mut app, &ctx);
        app.theme_preference = ModeChoice::Dark;
        assert_cached_matches_fresh(&mut app, &ctx);
        app.quick_tool = QuickTool::EditText;
        assert_cached_matches_fresh(&mut app, &ctx);
        app.redact_search_open = true;
        assert_cached_matches_fresh(&mut app, &ctx);
    }
}
