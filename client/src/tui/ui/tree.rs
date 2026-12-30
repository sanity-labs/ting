//! Tree pane rendering: expanded folder hierarchy, message counts, workflow
//! glyphs and folder workflow rollups.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tui::app::{App, Focus};
use crate::tui::model::{ResourceKind, TreeRow};
use crate::tui::text::{truncate, width};
use crate::tui::theme::*;

pub fn draw_tree(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    app.tree_viewport_height = area.height as usize;
    app.ensure_selected_visible();

    let visible_h = area.height as usize;
    let total = app.tree_rows.len();
    let start = app.tree_scroll.min(total);
    let end = (start + visible_h).min(total);
    let tree_focused = app.focus == Focus::Tree;

    for (offset, idx) in (start..end).enumerate() {
        let row_area = Rect::new(area.x, area.y + offset as u16, area.width, 1);
        let selected = idx == app.selected_index;
        let row = &app.tree_rows[idx];
        let line = render_row(
            row,
            selected,
            tree_focused,
            area.width as usize,
            app,
            palette,
        );
        frame.render_widget(Paragraph::new(line), row_area);
    }
}

fn render_row(
    row: &TreeRow,
    selected: bool,
    tree_focused: bool,
    max_w: usize,
    app: &App,
    palette: &Palette,
) -> Line<'static> {
    let bg = if selected {
        if tree_focused {
            palette.panel_hi
        } else {
            palette.panel
        }
    } else {
        palette.canvas
    };

    match row {
        TreeRow::More { depth, .. } => {
            let indent = "  ".repeat(*depth + 1);
            let txt = truncate(&format!(" {indent}… more items (500 shown)"), max_w);
            let pad = max_w.saturating_sub(width(&txt));
            Line::from(vec![
                Span::styled(txt, on(palette.dim, bg)),
                Span::styled(" ".repeat(pad), bg_fill(bg)),
            ])
        }
        TreeRow::Error { depth, message, .. } => {
            let indent = "  ".repeat(*depth + 1);
            let txt = truncate(&format!(" {indent}! {message}"), max_w);
            let pad = max_w.saturating_sub(width(&txt));
            Line::from(vec![
                Span::styled(txt, on(palette.err, bg)),
                Span::styled(" ".repeat(pad), bg_fill(bg)),
            ])
        }
        TreeRow::Node {
            path,
            name,
            kind,
            depth,
            expanded,
            messages,
            workflow,
            workflow_rollup,
            ..
        } => {
            // Left prefix: selection marker + depth indent + folder chevron / leaf spacing.
            let marker = if selected { "›" } else { " " };
            let marker_style = if selected {
                if tree_focused {
                    bold_on(palette.accent, bg)
                } else {
                    on(palette.muted, bg)
                }
            } else {
                bg_fill(bg)
            };

            let indent = "  ".repeat(*depth);
            let glyph = match kind {
                ResourceKind::Folder => {
                    if *expanded {
                        "▾ "
                    } else {
                        "▸ "
                    }
                }
                ResourceKind::File => "  ",
            };

            // Right badges: optional message count (`✉ N`) and workflow (`◐` / `○` / `◐ N`).
            let mut right_spans: Vec<(String, Style)> = Vec::new();
            let mut right_w = 0usize;

            let active_tree = tree_focused && !app.header_selected;
            if *messages > 0 {
                let s = format!("✉ {messages}");
                right_w += width(&s);
                let st = if !active_tree {
                    on(palette.dim, bg)
                } else if selected {
                    on(palette.soft, bg)
                } else {
                    on(palette.muted, bg)
                };
                right_spans.push((s, st));
            }

            if let Some(wf) = workflow {
                if !right_spans.is_empty() {
                    right_spans.push(("  ".to_owned(), bg_fill(bg)));
                    right_w += 2;
                }
                let s = wf.glyph().to_owned();
                right_w += width(&s);
                let col = if !active_tree {
                    palette.dim
                } else if wf.is_in_progress() {
                    palette.warn
                } else {
                    palette.muted
                };
                right_spans.push((s, on(col, bg)));
            }
            if *kind == ResourceKind::Folder && *workflow_rollup > 0 {
                if !right_spans.is_empty() {
                    right_spans.push(("  ".to_owned(), bg_fill(bg)));
                    right_w += 2;
                }
                let has_active = folder_has_in_progress(app, path);
                let wf_glyph = if has_active { "◐" } else { "○" };
                let s = format!("{wf_glyph} {workflow_rollup} wf");
                right_w += width(&s);
                let col = if !active_tree {
                    palette.dim
                } else if has_active {
                    palette.warn
                } else {
                    palette.muted
                };
                right_spans.push((s, on(col, bg)));
            }

            let prefix_w = 1 + indent.len() + width(glyph);
            // Reserve 1 trailing space and at least 1 space before badges if any exist.
            let right_total = if right_w > 0 { right_w + 2 } else { 1 };
            let name_budget = max_w.saturating_sub(prefix_w + right_total).max(1);
            let shown_name = truncate(name, name_budget);
            let shown_name_w = width(&shown_name);

            let name_style = if !active_tree {
                if selected {
                    on(palette.soft, bg)
                } else {
                    on(palette.dim, bg)
                }
            } else if selected {
                bold_on(palette.peak, bg)
            } else if *kind == ResourceKind::Folder {
                on(palette.text, bg)
            } else {
                on(palette.soft, bg)
            };

            let glyph_col = if active_tree {
                palette.muted
            } else {
                palette.dim
            };

            let mut spans = vec![
                Span::styled(marker, marker_style),
                Span::styled(indent, bg_fill(bg)),
                Span::styled(glyph, on(glyph_col, bg)),
                Span::styled(shown_name, name_style),
            ];

            let used_left = prefix_w + shown_name_w;
            let gap = max_w.saturating_sub(used_left + right_w + 1);
            if gap > 0 {
                spans.push(Span::styled(" ".repeat(gap), bg_fill(bg)));
            }
            for (s, st) in right_spans {
                spans.push(Span::styled(s, st));
            }
            if used_left + gap + right_w < max_w {
                spans.push(Span::styled(" ", bg_fill(bg)));
            }
            Line::from(spans)
        }
    }
}

fn folder_has_in_progress(app: &App, folder: &str) -> bool {
    if folder == "/" {
        return app
            .model
            .workflows
            .iter()
            .any(|w| w.is_in_progress() && w.path != "/" && w.path.starts_with('/'));
    }
    let prefix = format!("{folder}/");
    app.model
        .workflows
        .iter()
        .any(|w| w.is_in_progress() && w.path.starts_with(&prefix))
}
