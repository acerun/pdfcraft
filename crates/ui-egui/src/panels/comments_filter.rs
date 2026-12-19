//! Visual chip-and-swatch filter popover for the Comments panel.
//!
//! Renders an elevated popover below the filter funnel button with:
//! - Checkmark toggle chips (`Checked` / `Unchecked`)
//! - `STATUS` selectable chips (accent fill when active, outlined pill when inactive)
//! - `COMMENT BY` selectable reviewer chips
//! - `TYPES` selectable annotation-type chips
//! - `COLOR` circular swatches with active outer ring and contrast-safe checkmark
//! - `Hide All Comments` toggle switch
//! - Footer with `Clear All` and `Apply` pill button

use std::collections::{HashMap, HashSet};

use craft::review::ui::annotate::AnnotateWords;
use craft::review::ui::comments::{CommentsPanelState, CommentsWords};
use craft::review::{AnnotationKind, CommentFilter, CommentThread, ReviewStatus};
use craft::theme::Rgba;
use craft::ui::contract::{Bind, ShowContainer as _};
use craft::ui::popover::Popover;
use craft::ui::runtime::env::Env;
use egui::{Align, Color32, CornerRadius, FontId, Layout, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};

const POPOVER_WIDTH: f32 = 268.0;
const POPOVER_MAX_HEIGHT: f32 = 460.0;
const CHIP_HEIGHT: f32 = 26.0;
const CHIP_PAD_X: f32 = 10.0;
const CHIP_RADIUS: u8 = 5;
const SWATCH_DIAMETER: f32 = 28.0;
const SWITCH_SIZE: Vec2 = vec2(36.0, 20.0);
/// Squared Euclidean sRGB threshold below which two raw comment colours are visually
/// indistinguishable (e.g. `#FF484A` vs `#FF494B` from PDF/XFDF float rounding) and merge into
/// one filter swatch. Distance <= 16 keeps distinct palette hues apart while merging near-clones.
const COLOR_MERGE_DIST_SQ: i32 = 16 * 16;

fn c32(rgba: Rgba) -> Color32 {
    let [r, g, b, a] = rgba.0;
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// Relative luminance (sRGB approximation) for picking high-contrast foreground ink over a swatch.
fn is_light_rgb([r, g, b]: [u8; 3]) -> bool {
    let luma = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    luma > 150.0
}

/// Positive-selection working draft edited inside the filter popover before clicking `Apply`.
///
/// An empty `selected_*` list means "no restriction on this facet (show all)". When one or more
/// entries are selected, applying converts the complement into [`CommentFilter`]'s `hidden_*`
/// vectors.
#[derive(Clone, Debug, Default, PartialEq)]
struct FilterDraft {
    selected_checks: Vec<bool>,
    selected_statuses: Vec<ReviewStatus>,
    selected_authors: Vec<String>,
    selected_types: Vec<Option<AnnotationKind>>,
    selected_colors: Vec<Option<[u8; 3]>>,
    hide_all: bool,
}

/// Visually clustered comment colour swatch backed by all raw PDF RGB values in that cluster so
/// near-identical shades (`#FF484A` and `#FF494B`) appear as one swatch and filter together.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ColorGroup {
    swatch: Option<[u8; 3]>,
    members: Vec<Option<[u8; 3]>>,
}

fn color_distance_sq(a: [u8; 3], b: [u8; 3]) -> i32 {
    let dr = i32::from(a[0]) - i32::from(b[0]);
    let dg = i32::from(a[1]) - i32::from(b[1]);
    let db = i32::from(a[2]) - i32::from(b[2]);
    dr * dr + dg * dg + db * db
}

fn group_colors(counts: HashMap<Option<[u8; 3]>, usize>) -> Vec<ColorGroup> {
    let mut has_none = false;
    let mut colored: Vec<([u8; 3], usize)> = Vec::new();
    for (color, count) in counts {
        match color {
            Some(rgb) => colored.push((rgb, count)),
            None => has_none = true,
        }
    }
    // Seed each cluster with the most frequent raw shade (tie-breaking deterministically by RGB).
    colored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut groups: Vec<ColorGroup> = Vec::new();
    for (rgb, _) in colored {
        let nearest = groups
            .iter()
            .enumerate()
            .filter_map(|(idx, group)| {
                let rep = group.swatch?;
                let d2 = color_distance_sq(rep, rgb);
                (d2 <= COLOR_MERGE_DIST_SQ).then_some((idx, d2))
            })
            .min_by_key(|&(_, d2)| d2);
        if let Some((idx, _)) = nearest {
            groups[idx].members.push(Some(rgb));
        } else {
            groups.push(ColorGroup { swatch: Some(rgb), members: vec![Some(rgb)] });
        }
    }

    groups.sort_by(|a, b| match (a.swatch, b.swatch) {
        (Some(ca), Some(cb)) => color_sort_key(ca).cmp(&color_sort_key(cb)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    if has_none {
        groups.push(ColorGroup { swatch: None, members: vec![None] });
    }
    groups
}

/// Distinct filterable values collected from the document's comment threads.
struct Facets {
    statuses: Vec<ReviewStatus>,
    authors: Vec<String>,
    types: Vec<(Option<AnnotationKind>, String)>,
    colors: Vec<ColorGroup>,
}

impl Facets {
    fn from_threads(threads: &[CommentThread], words: &CommentsWords, kinds: &AnnotateWords, filter: &CommentFilter) -> Self {
        let mut present_statuses = HashSet::new();
        let mut author_set = HashSet::new();
        let mut kind_set = HashSet::new();
        let mut color_counts: HashMap<Option<[u8; 3]>, usize> = HashMap::new();

        for thread in threads {
            if thread.statuses.is_empty() {
                present_statuses.insert(ReviewStatus::None);
            } else {
                for st in &thread.statuses {
                    present_statuses.insert(st.status);
                }
            }
            let author = thread.messages.first().map_or("", |m| m.author.as_str());
            author_set.insert(author.to_owned());
            kind_set.insert(thread.kind);
            *color_counts.entry(thread.color).or_insert(0) += 1;
        }

        // Preserve any status currently allowed by an active filter so the user can always see/deselect it.
        if !filter.hidden_statuses.is_empty() {
            for st in ReviewStatus::MENU {
                if !filter.hidden_statuses.contains(&st) {
                    present_statuses.insert(st);
                }
            }
        }

        let statuses: Vec<ReviewStatus> = if present_statuses.is_empty() {
            ReviewStatus::MENU.to_vec()
        } else {
            ReviewStatus::MENU.into_iter().filter(|st| present_statuses.contains(st)).collect()
        };

        let mut authors: Vec<String> = author_set.into_iter().collect();
        authors.sort_by_cached_key(|a| a.to_lowercase());

        let mut types: Vec<(Option<AnnotationKind>, String)> = kind_set.into_iter().map(|k| (k, kind_display_name(words, kinds, k))).collect();
        types.sort_by_cached_key(|a| a.1.to_lowercase());

        let colors = group_colors(color_counts);

        Self { statuses, authors, types, colors }
    }
}

/// Hue-first ordering for color swatches so adjacent colors look harmonious.
fn color_sort_key([r, g, b]: [u8; 3]) -> (u16, u8, u8, u8) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if delta < 12 {
        return (360, r, g, b);
    }
    let hue = if max == r {
        60.0 * (((f32::from(g) - f32::from(b)) / f32::from(delta)).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((f32::from(b) - f32::from(r)) / f32::from(delta) + 2.0)
    } else {
        60.0 * ((f32::from(r) - f32::from(g)) / f32::from(delta) + 4.0)
    };
    (hue.round() as u16, r, g, b)
}

fn kind_display_name(words: &CommentsWords, kinds: &AnnotateWords, kind: Option<AnnotationKind>) -> String {
    kind.map_or_else(|| words.plain_kind.as_str().to_owned(), |kind| kinds.kind(kind).to_owned())
}

fn status_display_name(words: &CommentsWords, status: ReviewStatus) -> &str {
    match status {
        ReviewStatus::None => words.status_none.as_str(),
        ReviewStatus::Accepted => words.accepted.as_str(),
        ReviewStatus::Rejected => words.rejected.as_str(),
        ReviewStatus::Cancelled => words.cancelled.as_str(),
        ReviewStatus::Completed => words.completed.as_str(),
    }
}

fn color_accessible_name(words: &CommentsWords, color: Option<[u8; 3]>) -> String {
    match color {
        None => words.no_color.as_str().to_owned(),
        Some([r, g, b]) => format!("#{r:02X}{g:02X}{b:02X}"),
    }
}

impl FilterDraft {
    fn from_live(filter: &CommentFilter, facets: &Facets, hide_all: bool) -> Self {
        let selected_checks = if filter.hidden_checks.is_empty() {
            Vec::new()
        } else {
            [true, false].into_iter().filter(|m| !filter.hidden_checks.contains(m)).collect()
        };
        let selected_statuses = if filter.hidden_statuses.is_empty() {
            Vec::new()
        } else {
            ReviewStatus::MENU.into_iter().filter(|s| !filter.hidden_statuses.contains(s)).collect()
        };
        let selected_authors = if filter.hidden_authors.is_empty() {
            Vec::new()
        } else {
            facets.authors.iter().filter(|a| !filter.hidden_authors.contains(a)).cloned().collect()
        };
        let selected_types = if filter.hidden_types.is_empty() {
            Vec::new()
        } else {
            facets.types.iter().map(|(k, _)| *k).filter(|k| !filter.hidden_types.contains(k)).collect()
        };
        let selected_colors = if filter.hidden_colors.is_empty() {
            Vec::new()
        } else {
            facets.colors.iter().filter(|group| group.members.iter().any(|c| !filter.hidden_colors.contains(c))).map(|group| group.swatch).collect()
        };
        Self { selected_checks, selected_statuses, selected_authors, selected_types, selected_colors, hide_all }
    }

    fn to_filter(&self, facets: &Facets) -> CommentFilter {
        let hidden_checks = if self.selected_checks.is_empty() {
            Vec::new()
        } else {
            [true, false].into_iter().filter(|m| !self.selected_checks.contains(m)).collect()
        };
        let hidden_statuses = if self.selected_statuses.is_empty() {
            Vec::new()
        } else {
            ReviewStatus::MENU.into_iter().filter(|s| !self.selected_statuses.contains(s)).collect()
        };
        let hidden_authors = if self.selected_authors.is_empty() {
            Vec::new()
        } else {
            facets.authors.iter().filter(|a| !self.selected_authors.contains(a)).cloned().collect()
        };
        let hidden_types = if self.selected_types.is_empty() {
            Vec::new()
        } else {
            facets.types.iter().map(|(k, _)| *k).filter(|k| !self.selected_types.contains(k)).collect()
        };
        let hidden_colors = if self.selected_colors.is_empty() {
            Vec::new()
        } else {
            facets
                .colors
                .iter()
                .filter(|group| !self.selected_colors.contains(&group.swatch))
                .flat_map(|group| group.members.iter().copied())
                .collect()
        };
        CommentFilter { hidden_types, hidden_authors, hidden_statuses, hidden_colors, hidden_checks }
    }

    fn is_any_selected(&self) -> bool {
        !self.selected_checks.is_empty()
            || !self.selected_statuses.is_empty()
            || !self.selected_authors.is_empty()
            || !self.selected_types.is_empty()
            || !self.selected_colors.is_empty()
            || self.hide_all
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

fn toggle_item<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if let Some(pos) = list.iter().position(|v| *v == item) {
        list.remove(pos);
    } else {
        list.push(item);
    }
}

/// Paints an accent indicator badge dot on the top-right corner of the filter funnel button when
/// any filter or `Hide All Comments` is active.
pub(super) fn paint_active_dot(ui: &Ui, button: &Response) {
    let env = Env::of(ui);
    let accent = c32(env.tokens.color.accent.solid);
    let halo = c32(env.tokens.color.surface.panel);
    let center = pos2(button.rect.right() - 4.5, button.rect.top() + 4.5);
    ui.painter().circle_filled(center, 4.5, halo);
    ui.painter().circle_filled(center, 3.2, accent);
}

/// Shows the visual filter popover anchored to `opener`. Returns `Some("comment.hide_all")` when
/// the user toggled `Hide All Comments` and confirmed with `Apply` or `Clear All`.
pub(super) fn show(
    ui: &mut Ui,
    opener: &Response,
    threads: &[CommentThread],
    state: &mut CommentsPanelState,
    comments_hidden: bool,
    can_hide_all: bool,
) -> Option<&'static str> {
    let open_key = opener.id.with("comment-filter-open");
    let draft_key = opener.id.with("comment-filter-draft");
    let baseline_key = opener.id.with("comment-filter-baseline");

    let mut open = ui.memory(|m| m.data.get_temp::<bool>(open_key)).unwrap_or(false);
    let opening = craft::ui::contract::clicked(opener);
    if opening {
        open = !open;
    }

    if !open {
        ui.memory_mut(|m| m.data.insert_temp(open_key, false));
        return None;
    }

    let env = Env::of(ui);
    let words = env.words::<CommentsWords>();
    let kinds = env.words::<AnnotateWords>();
    let facets = Facets::from_threads(threads, &words, &kinds, &state.filter);

    let mut draft = if opening {
        let initial = FilterDraft::from_live(&state.filter, &facets, comments_hidden);
        ui.memory_mut(|m| {
            m.data.insert_temp(draft_key, initial.clone());
            m.data.insert_temp(baseline_key, initial.clone());
        });
        initial
    } else {
        ui.memory(|m| m.data.get_temp::<FilterDraft>(draft_key)).unwrap_or_else(|| FilterDraft::from_live(&state.filter, &facets, comments_hidden))
    };
    let baseline = ui.memory(|m| m.data.get_temp::<FilterDraft>(baseline_key)).unwrap_or_else(|| draft.clone());

    let mut command: Option<&'static str> = None;
    let mut apply_now = false;
    let mut clear_now = false;

    Popover::new(tl!("Filter comments").to_string(), Bind::bound(&mut open)).opened_by(opener).show(ui, |ui, _| {
        ui.set_min_width(POPOVER_WIDTH);
        ui.set_max_width(POPOVER_WIDTH);
        let inner_w = POPOVER_WIDTH - 8.0;
        let scroll_content_w = inner_w - 8.0;
        egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 2)).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 8.0);
            egui::ScrollArea::vertical().id_salt(opener.id.with("filter-scroll")).max_height(POPOVER_MAX_HEIGHT).auto_shrink([false, true]).show(
                ui,
                |ui| {
                    // Inner margin inside the ScrollArea keeps top/left focus rings and swatch halos unclipped.
                    egui::Frame::NONE.inner_margin(egui::Margin { left: 4, right: 4, top: 6, bottom: 6 }).show(ui, |ui| {
                        ui.set_width(scroll_content_w);

                        // Top row: Checked / Unchecked pills.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                            for (marked, label) in [(true, words.checked.as_str()), (false, words.unchecked.as_str())] {
                                let selected = draft.selected_checks.contains(&marked);
                                if filter_chip(ui, label, selected, scroll_content_w).clicked() {
                                    toggle_item(&mut draft.selected_checks, marked);
                                }
                            }
                        });

                        // STATUS section.
                        ui.add_space(8.0);
                        section_heading(ui, tl!("STATUS"));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                            for &status in &facets.statuses {
                                let selected = draft.selected_statuses.contains(&status);
                                if filter_chip(ui, status_display_name(&words, status), selected, scroll_content_w).clicked() {
                                    toggle_item(&mut draft.selected_statuses, status);
                                }
                            }
                        });

                        // COMMENT BY section.
                        if !facets.authors.is_empty() {
                            ui.add_space(6.0);
                            section_heading(ui, tl!("COMMENT BY"));
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                for author in &facets.authors {
                                    let label = if author.is_empty() { words.unknown_author.as_str() } else { author.as_str() };
                                    let selected = draft.selected_authors.iter().any(|a| a == author);
                                    if filter_chip(ui, label, selected, scroll_content_w).clicked() {
                                        toggle_item(&mut draft.selected_authors, author.clone());
                                    }
                                }
                            });
                        }

                        // TYPES section.
                        if !facets.types.is_empty() {
                            ui.add_space(6.0);
                            section_heading(ui, tl!("TYPES"));
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                for (kind, label) in &facets.types {
                                    let selected = draft.selected_types.contains(kind);
                                    if filter_chip(ui, label, selected, scroll_content_w).clicked() {
                                        toggle_item(&mut draft.selected_types, *kind);
                                    }
                                }
                            });
                        }

                        // COLOR section.
                        if !facets.colors.is_empty() {
                            ui.add_space(6.0);
                            section_heading(ui, tl!("COLOR"));
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(10.0, 8.0);
                                for group in &facets.colors {
                                    let selected = draft.selected_colors.contains(&group.swatch);
                                    let name = color_accessible_name(&words, group.swatch);
                                    if color_swatch_circle(ui, group.swatch, &name, selected).clicked() {
                                        toggle_item(&mut draft.selected_colors, group.swatch);
                                    }
                                }
                            });
                        }

                        // Hide All Comments toggle row.
                        if can_hide_all {
                            ui.add_space(8.0);
                            if hide_all_switch_row(ui, tl!("Hide All Comments"), draft.hide_all) {
                                draft.hide_all = !draft.hide_all;
                            }
                        }
                    });
                },
            );

            ui.add_space(4.0);
            let (div_rect, _) = ui.allocate_exact_size(vec2(inner_w, 1.0), Sense::hover());
            if ui.is_rect_visible(div_rect) {
                ui.painter().hline(div_rect.x_range(), div_rect.center().y, Stroke::new(1.0, c32(env.tokens.color.line.border)));
            }
            ui.add_space(6.0);

            // Footer: Clear All (left) and Apply pill (right).
            let can_clear = draft.is_any_selected() || state.filter.is_active() || comments_hidden;
            let dirty = draft != baseline || draft.to_filter(&facets) != state.filter || draft.hide_all != comments_hidden;
            ui.horizontal(|ui| {
                ui.set_width(inner_w);
                if clear_all_button(ui, tl!("Clear All"), can_clear).clicked() && can_clear {
                    clear_now = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if apply_pill_button(ui, tl!("Apply"), dirty).clicked() && dirty {
                        apply_now = true;
                    }
                });
            });
        });
    });

    if clear_now {
        draft.clear();
        state.filter.clear();
        if comments_hidden && can_hide_all {
            command = Some("comment.hide_all");
        }
        ui.memory_mut(|m| {
            m.data.insert_temp(draft_key, draft.clone());
            m.data.insert_temp(baseline_key, draft.clone());
        });
    } else if apply_now {
        state.filter = draft.to_filter(&facets);
        if draft.hide_all != comments_hidden && can_hide_all {
            command = Some("comment.hide_all");
        }
        open = false;
        ui.memory_mut(|m| {
            m.data.insert_temp(draft_key, draft.clone());
            m.data.insert_temp(baseline_key, draft.clone());
        });
    } else {
        ui.memory_mut(|m| m.data.insert_temp(draft_key, draft));
    }

    ui.memory_mut(|m| m.data.insert_temp(open_key, open));
    command
}

fn section_heading(ui: &mut Ui, label: &str) {
    let env = Env::of(ui);
    let color = c32(env.tokens.color.text.muted);
    ui.label(egui::RichText::new(label).size(11.0).strong().color(color));
}

/// Outlined pill chip (unselected) or solid accent chip (selected), with keyboard focus ring and
/// accessible checked state.
fn filter_chip(ui: &mut Ui, label: &str, selected: bool, max_width: f32) -> Response {
    let env = Env::of(ui);
    let tokens = &env.tokens.color;
    let font = FontId::proportional(12.5);
    let max_text_w = (max_width - 2.0 * CHIP_PAD_X).max(40.0);
    let galley = ui.painter().layout(label.to_owned(), font.clone(), Color32::PLACEHOLDER, max_text_w);
    let clipped = galley.rect.height() > CHIP_HEIGHT;
    let display_galley = if clipped {
        // Single-line truncated display; full label appears in the hover tooltip.
        let mut job = egui::text::LayoutJob::single_section(label.to_owned(), egui::TextFormat::simple(font, Color32::PLACEHOLDER));
        job.wrap = egui::text::TextWrapping { max_width: max_text_w, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
        ui.fonts_mut(|f| f.layout_job(job))
    } else {
        galley
    };
    let desired = vec2((display_galley.size().x + 2.0 * CHIP_PAD_X).clamp(42.0, max_width), CHIP_HEIGHT);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, selected, label));

    if ui.is_rect_visible(rect) {
        let (fill, stroke_color, text_color) = if selected {
            let bg = if resp.is_pointer_button_down_on() {
                c32(tokens.accent.strong_pressed)
            } else if resp.hovered() {
                c32(tokens.accent.strong_hover)
            } else {
                c32(tokens.accent.strong)
            };
            (bg, bg, c32(tokens.text.on_strong))
        } else {
            let bg = if resp.is_pointer_button_down_on() {
                c32(tokens.state.pressed)
            } else if resp.hovered() {
                c32(tokens.state.hover)
            } else {
                c32(tokens.surface.raised)
            };
            let border = if resp.hovered() { c32(tokens.line.outline) } else { c32(tokens.line.control_edge) };
            (bg, border, c32(tokens.text.normal))
        };
        let radius = CornerRadius::same(CHIP_RADIUS);
        ui.painter().rect(rect, radius, fill, Stroke::new(1.0, stroke_color), StrokeKind::Inside);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(1.5),
                CornerRadius::same(CHIP_RADIUS + 1),
                Stroke::new(2.0, c32(tokens.line.focus)),
                StrokeKind::Outside,
            );
        }
        let text_pos = pos2(rect.center().x - display_galley.size().x * 0.5, rect.center().y - display_galley.size().y * 0.5);
        ui.painter().galley(text_pos, display_galley, text_color);
    }
    if clipped { resp.on_hover_text(label) } else { resp }
}

/// Large circular color swatch with subtle neutral border, and an outer accent ring + contrast-safe
/// checkmark when selected.
fn color_swatch_circle(ui: &mut Ui, color: Option<[u8; 3]>, accessible_name: &str, selected: bool) -> Response {
    let env = Env::of(ui);
    let tokens = &env.tokens.color;
    let outer_size = SWATCH_DIAMETER + 6.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(outer_size, outer_size), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, selected, accessible_name));

    if ui.is_rect_visible(rect) {
        let center = rect.center();
        let radius = SWATCH_DIAMETER * 0.5;
        let painter = ui.painter();

        if selected {
            painter.circle_stroke(center, radius + 2.5, Stroke::new(2.0, c32(tokens.accent.solid)));
        } else if resp.hovered() {
            painter.circle_stroke(center, radius + 2.0, Stroke::new(1.5, c32(tokens.line.outline)));
        }

        match color {
            Some([r, g, b]) => {
                let fill = Color32::from_rgb(r, g, b);
                painter.circle_filled(center, radius, fill);
                painter.circle_stroke(center, radius, Stroke::new(1.0, c32(tokens.line.border)));
                if selected {
                    let check_ink = if is_light_rgb([r, g, b]) { Color32::from_rgb(24, 24, 28) } else { Color32::WHITE };
                    paint_checkmark(painter, center, 6.0, check_ink);
                }
            }
            None => {
                painter.circle_filled(center, radius, c32(tokens.surface.sunken));
                painter.circle_stroke(center, radius, Stroke::new(1.0, c32(tokens.line.control_edge)));
                let d = radius * 0.55;
                painter.line_segment([pos2(center.x - d, center.y + d), pos2(center.x + d, center.y - d)], Stroke::new(1.5, c32(tokens.text.muted)));
                if selected {
                    paint_checkmark(painter, center, 6.0, c32(tokens.accent.solid));
                }
            }
        }

        if resp.has_focus() {
            painter.circle_stroke(center, radius + 4.0, Stroke::new(2.0, c32(tokens.line.focus)));
        }
    }
    resp.on_hover_text(accessible_name)
}

fn paint_checkmark(painter: &egui::Painter, center: Pos2, scale: f32, color: Color32) {
    let p1 = pos2(center.x - scale * 0.65, center.y + scale * 0.05);
    let p2 = pos2(center.x - scale * 0.15, center.y + scale * 0.55);
    let p3 = pos2(center.x + scale * 0.72, center.y - scale * 0.48);
    let stroke = Stroke::new(2.1, color);
    painter.line_segment([p1, p2], stroke);
    painter.line_segment([p2, p3], stroke);
}

/// Pill toggle switch + bold label row (`Hide All Comments`). Returns `true` when toggled.
fn hide_all_switch_row(ui: &mut Ui, label: &str, on: bool) -> bool {
    let env = Env::of(ui);
    let tokens = &env.tokens.color;
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, c32(tokens.text.normal));
    let total_w = SWITCH_SIZE.x + 10.0 + galley.size().x;
    let total_h = SWITCH_SIZE.y.max(galley.size().y).max(24.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, total_h), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, label));

    if ui.is_rect_visible(rect) {
        let track = Rect::from_min_size(pos2(rect.left(), rect.center().y - SWITCH_SIZE.y * 0.5), SWITCH_SIZE);
        let track_radius = CornerRadius::same((SWITCH_SIZE.y * 0.5).round() as u8);
        let track_fill = if on {
            if resp.hovered() { c32(tokens.accent.hover) } else { c32(tokens.accent.solid) }
        } else if resp.hovered() {
            c32(tokens.line.outline)
        } else {
            c32(tokens.line.control_edge)
        };
        ui.painter().rect_filled(track, track_radius, track_fill);

        let knob_r = SWITCH_SIZE.y * 0.5 - 2.5;
        let knob_x = if on { track.right() - knob_r - 2.5 } else { track.left() + knob_r + 2.5 };
        let knob_center = pos2(knob_x, track.center().y);
        ui.painter().circle_filled(knob_center, knob_r, c32(tokens.surface.knob));
        ui.painter().circle_stroke(knob_center, knob_r, Stroke::new(1.0, c32(tokens.line.knob_edge)));

        if resp.has_focus() {
            ui.painter().rect_stroke(track.expand(2.0), CornerRadius::same(12), Stroke::new(2.0, c32(tokens.line.focus)), StrokeKind::Outside);
        }

        let label_pos = pos2(track.right() + 10.0, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(label_pos, galley, c32(tokens.text.normal));
    }
    resp.clicked()
}

fn clear_all_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let env = Env::of(ui);
    let tokens = &env.tokens.color;
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 8.0, 28.0), if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let color = if !enabled {
            c32(tokens.text.disabled)
        } else if resp.hovered() {
            c32(tokens.accent.strong_hover)
        } else {
            c32(tokens.accent.text)
        };
        let pos = pos2(rect.left() + 4.0, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(pos, galley, color);
        if resp.has_focus() && enabled {
            ui.painter().rect_stroke(rect, CornerRadius::same(4), Stroke::new(2.0, c32(tokens.line.focus)), StrokeKind::Outside);
        }
    }
    resp
}

fn apply_pill_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let env = Env::of(ui);
    let tokens = &env.tokens.color;
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let size = vec2((galley.size().x + 28.0).max(72.0), 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if ui.is_rect_visible(rect) {
        let (fill, border, text_color) = if enabled {
            let bg = if resp.is_pointer_button_down_on() {
                c32(tokens.accent.strong_pressed)
            } else if resp.hovered() {
                c32(tokens.accent.strong_hover)
            } else {
                c32(tokens.accent.strong)
            };
            (bg, bg, c32(tokens.text.on_strong))
        } else {
            (c32(tokens.state.disabled_fill), c32(tokens.line.border), c32(tokens.text.disabled))
        };
        let radius = CornerRadius::same(15);
        ui.painter().rect(rect, radius, fill, Stroke::new(1.0, border), StrokeKind::Inside);
        if resp.has_focus() && enabled {
            ui.painter().rect_stroke(rect.expand(1.5), CornerRadius::same(16), Stroke::new(2.0, c32(tokens.line.focus)), StrokeKind::Outside);
        }
        let pos = pos2(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(pos, galley, text_color);
    }
    resp
}

#[cfg(test)]
mod tests {
    use craft::review::{CommentAnchor, CommentMessage, ReviewerStatus, ThreadId};

    use super::*;

    fn sample_threads() -> Vec<CommentThread> {
        let mk = |id: u64, author: &str, kind: AnnotationKind, color: Option<[u8; 3]>, status: Option<ReviewStatus>, marked: bool| CommentThread {
            id: ThreadId(id),
            anchor: CommentAnchor::Page { page: 0, at: [10.0, 20.0] },
            kind: Some(kind),
            color,
            messages: vec![CommentMessage {
                author: author.into(),
                created: 1,
                modified: None,
                text: format!("note {id}"),
                reactions: Vec::new(),
                read: true,
                deletable: true,
            }],
            statuses: status.map(|s| vec![ReviewerStatus { reviewer: author.into(), status: s, text: String::new() }]).unwrap_or_default(),
            reply_statuses: Vec::new(),
            marked,
            locked: false,
            resolved: false,
        };
        vec![
            mk(1, "Alice", AnnotationKind::Highlight, Some([255, 209, 0]), None, false),
            mk(2, "Bob", AnnotationKind::Note, Some([56, 152, 255]), Some(ReviewStatus::Accepted), true),
        ]
    }

    #[test]
    fn positive_chip_selection_maps_cleanly_to_comment_filter_and_back() {
        let threads = sample_threads();
        let facets = Facets {
            statuses: vec![ReviewStatus::None, ReviewStatus::Accepted],
            authors: vec!["Alice".into(), "Bob".into()],
            types: vec![(Some(AnnotationKind::Highlight), "Highlight".into()), (Some(AnnotationKind::Note), "Note".into())],
            colors: vec![
                ColorGroup { swatch: Some([56, 152, 255]), members: vec![Some([56, 152, 255])] },
                ColorGroup { swatch: Some([255, 209, 0]), members: vec![Some([255, 209, 0])] },
            ],
        };

        // Empty draft => unrestricted filter showing every thread.
        let mut draft = FilterDraft::from_live(&CommentFilter::default(), &facets, false);
        assert!(!draft.is_any_selected());
        let f0 = draft.to_filter(&facets);
        assert!(!f0.is_active());
        assert!(threads.iter().all(|t| f0.shows(t)));

        // Selecting Accepted hides every other status (including None, Rejected, Cancelled, Completed).
        toggle_item(&mut draft.selected_statuses, ReviewStatus::Accepted);
        let f1 = draft.to_filter(&facets);
        assert!(!f1.shows(&threads[0]), "None status is hidden");
        assert!(f1.shows(&threads[1]), "Accepted status is shown");

        // Reconstructing draft from the live filter keeps only Accepted selected.
        let roundtrip = FilterDraft::from_live(&f1, &facets, false);
        assert_eq!(roundtrip.selected_statuses, vec![ReviewStatus::Accepted]);
        assert!(roundtrip.selected_authors.is_empty());

        // Adding Author=Alice and Color=Yellow yields an AND filter across facets.
        toggle_item(&mut draft.selected_authors, "Alice".to_owned());
        let f2 = draft.to_filter(&facets);
        assert!(!f2.shows(&threads[0]), "Alice lacks Accepted status");
        assert!(!f2.shows(&threads[1]), "Bob is not Alice");

        // Clear restores unrestricted state.
        draft.clear();
        assert!(!draft.is_any_selected());
        assert!(!draft.to_filter(&facets).is_active());
    }

    #[test]
    fn near_identical_colors_merge_into_one_swatch_and_filter_together() {
        let mut counts = HashMap::new();
        counts.insert(Some([255, 72, 74]), 10);
        counts.insert(Some([255, 73, 75]), 4);
        counts.insert(Some([255, 209, 0]), 8);
        counts.insert(Some([60, 169, 255]), 3);
        let groups = group_colors(counts);
        assert_eq!(groups.len(), 3, "near-identical reds merge into a single swatch");
        let red_group = groups.iter().find(|g| g.swatch == Some([255, 72, 74])).expect("dominant red kept as swatch");
        assert!(red_group.members.contains(&Some([255, 72, 74])));
        assert!(red_group.members.contains(&Some([255, 73, 75])));

        let facets = Facets { statuses: Vec::new(), authors: Vec::new(), types: Vec::new(), colors: groups };
        let mut draft = FilterDraft::default();
        toggle_item(&mut draft.selected_colors, Some([255, 209, 0]));
        let filter = draft.to_filter(&facets);
        assert!(filter.hidden_colors.contains(&Some([255, 72, 74])));
        assert!(filter.hidden_colors.contains(&Some([255, 73, 75])));
        assert!(!filter.hidden_colors.contains(&Some([255, 209, 0])));

        let mut red_only = FilterDraft::default();
        toggle_item(&mut red_only.selected_colors, Some([255, 72, 74]));
        let red_filter = red_only.to_filter(&facets);
        assert!(!red_filter.hidden_colors.contains(&Some([255, 72, 74])));
        assert!(!red_filter.hidden_colors.contains(&Some([255, 73, 75])));
        assert!(red_filter.hidden_colors.contains(&Some([255, 209, 0])));
    }
}
