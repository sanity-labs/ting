//! Tree pane rendering: expanded folder hierarchy, message counts, workflow
//! glyphs and folder workflow rollups.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tui::app::{App, CursorStop, Focus};
use crate::tui::model::{ResourceKind, TreeRow, WorkflowRollup};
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
            name,
            kind,
            depth,
            expanded,
            workflow,
            workflow_rollup,
            ..
        } => {
            let active_tree = tree_focused && !app.header_selected;
            let on_chat_stop = selected && app.cursor_stop == CursorStop::Chat;
            let on_name_stop = selected && app.cursor_stop == CursorStop::Name;
            let row_bg = if on_name_stop { bg } else { palette.canvas };

            // Left prefix: selection marker + depth indent + folder chevron / leaf spacing.
            let marker = if on_name_stop { "›" } else { " " };
            let marker_style = if on_name_stop {
                if active_tree {
                    bold_on(palette.accent, row_bg)
                } else {
                    on(palette.muted, row_bg)
                }
            } else {
                bg_fill(row_bg)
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

            // Right badge: message count (`✉ N`), or faint empty `✉` only while
            // the cursor is on this row's chat stop with 0 messages.
            let display_msgs = row.display_messages();
            let chat_badge: Option<(String, Style)> = if display_msgs > 0 {
                let s = if on_chat_stop {
                    format!("›✉ {display_msgs}")
                } else {
                    format!("✉ {display_msgs}")
                };
                let st = if on_chat_stop {
                    let chat_bg = if active_tree {
                        palette.panel_hi
                    } else {
                        palette.selection_muted
                    };
                    if active_tree {
                        bold_on(palette.peak, chat_bg)
                    } else {
                        on(palette.soft, chat_bg)
                    }
                } else if !active_tree {
                    on(palette.dim, row_bg)
                } else if selected {
                    on(palette.soft, row_bg)
                } else {
                    on(palette.muted, row_bg)
                };
                Some((s, st))
            } else if on_chat_stop {
                let chat_bg = if active_tree {
                    palette.panel_hi
                } else {
                    palette.selection_muted
                };
                let fg = if active_tree {
                    palette.muted
                } else {
                    palette.dim
                };
                Some(("›✉".to_owned(), on(fg, chat_bg)))
            } else {
                None
            };

            let right_w = chat_badge.as_ref().map_or(0, |(s, _)| width(s));
            let prefix_w = 1 + indent.len() + width(glyph);
            // Reserve 1 trailing space and at least 1 space before the chat badge.
            let right_total = if right_w > 0 { right_w + 2 } else { 1 };
            let name_budget = max_w.saturating_sub(prefix_w + right_total).max(1);
            let shown_name = truncate(name, name_budget);
            let shown_name_w = width(&shown_name);

            // Workflow markers sit right after the name, only if space remains
            // so they never hide the name or the message count.
            let wf_summary = if *kind == ResourceKind::Folder && !*expanded {
                workflow_rollup.with_own(workflow.as_deref())
            } else {
                WorkflowRollup::default().with_own(workflow.as_deref())
            };
            let wf_avail = max_w.saturating_sub(prefix_w + shown_name_w + right_total);
            let wf_spans =
                format_workflow_markers(wf_summary, wf_avail, active_tree, *palette, row_bg);
            let wf_w: usize = wf_spans.iter().map(|s| width(&s.content)).sum();

            let name_style = if !active_tree {
                if selected {
                    on(palette.soft, row_bg)
                } else {
                    on(palette.dim, row_bg)
                }
            } else if on_name_stop {
                bold_on(palette.peak, row_bg)
            } else if on_chat_stop || *kind == ResourceKind::Folder {
                on(palette.text, row_bg)
            } else {
                on(palette.soft, row_bg)
            };

            let glyph_col = if active_tree {
                palette.muted
            } else {
                palette.dim
            };

            let mut spans = vec![
                Span::styled(marker, marker_style),
                Span::styled(indent, bg_fill(row_bg)),
                Span::styled(glyph, on(glyph_col, row_bg)),
                Span::styled(shown_name, name_style),
            ];
            spans.extend(wf_spans);

            let used_left = prefix_w + shown_name_w + wf_w;
            let gap = max_w.saturating_sub(used_left + right_w + 1);
            if gap > 0 {
                spans.push(Span::styled(" ".repeat(gap), bg_fill(row_bg)));
            }
            if let Some((s, st)) = chat_badge {
                spans.push(Span::styled(s, st));
            }
            if used_left + gap + right_w < max_w {
                spans.push(Span::styled(" ", bg_fill(row_bg)));
            }
            Line::from(spans)
        }
    }
}

/// Build workflow marker spans (` ◐◐○`, in progress first, at most 5 then `…`)
/// that fit strictly within `avail` columns (including the leading space).
fn format_workflow_markers(
    rollup: WorkflowRollup,
    avail: usize,
    active_tree: bool,
    palette: Palette,
    bg: Rgb,
) -> Vec<Span<'static>> {
    let total = rollup.total();
    if total == 0 || avail < 2 {
        return Vec::new();
    }
    let max_glyphs = (avail - 1).min(5);
    let need_ellipsis = total > 5 && avail > 6;
    let shown = total.min(max_glyphs);
    let shown_ip = rollup.in_progress.min(shown);
    let shown_pend = shown.saturating_sub(shown_ip);

    let mut out = vec![Span::styled(" ", bg_fill(bg))];
    if shown_ip > 0 {
        let col = if active_tree {
            palette.warn
        } else {
            palette.dim
        };
        out.push(Span::styled("◐".repeat(shown_ip), on(col, bg)));
    }
    if shown_pend > 0 {
        let col = if active_tree {
            palette.muted
        } else {
            palette.dim
        };
        out.push(Span::styled("○".repeat(shown_pend), on(col, bg)));
    }
    if need_ellipsis {
        let col = if active_tree {
            palette.muted
        } else {
            palette.dim
        };
        out.push(Span::styled("…", on(col, bg)));
    }
    out
}
