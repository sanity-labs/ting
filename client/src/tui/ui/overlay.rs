//! Centred modal overlays: Quick open (Names + Search), Registration form,
//! Ting picker, and Help. Background-filled panels matching Spinor's aesthetic.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use crate::tui::app::App;
use crate::tui::model::ResourceKind;
use crate::tui::overlays::{Overlay, QuickOpenState, RegisterField, RegisterForm, TingPickerState};
use crate::tui::text::{truncate, width};
use crate::tui::theme::*;

pub fn draw_overlay(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    let Some(overlay) = app.overlay.clone() else {
        return;
    };
    match overlay {
        Overlay::QuickOpen(state) => draw_quick_open(frame, area, app, &state, palette),
        Overlay::Register(form) => draw_register(frame, area, app, &form, palette),
        Overlay::TingPicker(picker) => draw_ting_picker(frame, area, app, &picker, palette),
        Overlay::Help => draw_help(frame, area, app, palette),
    }
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let rw = w.min(area.width.saturating_sub(2)).max(1);
    let rh = h.min(area.height.saturating_sub(2)).max(1);
    let x = area.x + area.width.saturating_sub(rw) / 2;
    let y = area.y + area.height.saturating_sub(rh) / 2;
    Rect::new(x, y, rw, rh)
}

fn draw_panel_shell(
    frame: &mut Frame,
    rect: Rect,
    title: &str,
    right_hint: &str,
    palette: &Palette,
) {
    let bg = palette.panel;
    frame.render_widget(Block::default().style(on(palette.text, bg)), rect);
    if rect.height == 0 || rect.width < 4 {
        return;
    }
    let avail = rect.width as usize;
    let rh_w = width(right_hint).min(avail / 2);
    let rh_shown = truncate(right_hint, rh_w);
    let rh_actual = width(&rh_shown);
    let title_budget = avail.saturating_sub(rh_actual + 4);
    let title_shown = truncate(title, title_budget);
    let title_w = width(&title_shown);
    let pad = avail.saturating_sub(1 + title_w + rh_actual + 1);

    let line = Line::from(vec![
        Span::styled(" ", bg_fill(bg)),
        Span::styled(title_shown, bold_on(palette.peak, bg)),
        Span::styled(" ".repeat(pad), bg_fill(bg)),
        Span::styled(rh_shown, on(palette.dim, bg)),
        Span::styled(" ", bg_fill(bg)),
    ]);
    frame.render_widget(
        Paragraph::new(line),
        Rect::new(rect.x, rect.y, rect.width, 1),
    );
}

fn draw_quick_open(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    state: &QuickOpenState,
    palette: &Palette,
) {
    let rect = centered(area, 72, 22);
    app.layout.overlay_area = Some(rect);
    app.layout.overlay_rows.clear();
    draw_panel_shell(frame, rect, "Quick open", "Enter open · Esc close", palette);
    if rect.height < 4 || rect.width < 12 {
        return;
    }

    let bg = palette.panel;
    let inner_w = rect.width.saturating_sub(2) as usize;

    // Row 1: input field.
    let input_rect = Rect::new(rect.x + 1, rect.y + 1, rect.width - 2, 1);
    frame.render_widget(
        Block::default().style(on(palette.text, palette.user_bg)),
        input_rect,
    );
    let prompt = " › ";
    let field_w = input_rect.width.saturating_sub(3) as usize;
    if state.query.is_empty() {
        let ph = truncate("Type a path or search text…", field_w);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prompt, bold_on(palette.accent, palette.user_bg)),
                Span::styled(ph, on(palette.muted, palette.user_bg)),
            ])),
            input_rect,
        );
        frame.set_cursor_position(Position::new(input_rect.x + 3, input_rect.y));
    } else {
        let shown = truncate(&state.query, field_w);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prompt, bold_on(palette.accent, palette.user_bg)),
                Span::styled(shown, on(palette.text, palette.user_bg)),
            ])),
            input_rect,
        );
        let prefix: String = state.query.chars().take(state.cursor).collect();
        let cx = (width(&prefix) as u16).min(field_w as u16);
        frame.set_cursor_position(Position::new(input_rect.x + 3 + cx, input_rect.y));
    }

    // Body rows: Names group + Search group.
    let mut y = rect.y + 3;
    let max_y = rect.y + rect.height.saturating_sub(1);

    let names = state.filtered_names(&app.names_index);
    let mut item_idx = 0usize;

    // Group 1: Names.
    if y < max_y {
        let header = if app.names_loading && app.names_index.is_empty() {
            " Names (loading…)"
        } else {
            " Names"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate(header, inner_w),
                bold_on(palette.muted, bg),
            ))),
            Rect::new(rect.x + 1, y, rect.width - 2, 1),
        );
        y += 1;
    }

    if names.is_empty() && y < max_y {
        let empty = if let Some(err) = &app.names_error {
            format!("  ! {err}")
        } else {
            "  No matching paths".to_owned()
        };
        let color = if app.names_error.is_some() {
            palette.err
        } else {
            palette.dim
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate(&empty, inner_w),
                on(color, bg),
            ))),
            Rect::new(rect.x + 1, y, rect.width - 2, 1),
        );
        y += 1;
    } else {
        for entry in &names {
            if y >= max_y {
                break;
            }
            let row_rect = Rect::new(rect.x + 1, y, rect.width - 2, 1);
            let sel = item_idx == state.selected;
            let row_bg = if sel { palette.panel_hi } else { bg };
            let marker = if sel { "› " } else { "  " };
            let kind_suffix = if entry.kind == ResourceKind::Folder && entry.path != "/" {
                "/"
            } else {
                ""
            };
            let label = format!("{}{kind_suffix}", entry.path);
            let shown = truncate(&label, inner_w.saturating_sub(3));
            let pad = inner_w.saturating_sub(2 + width(&shown));
            let line = Line::from(vec![
                Span::styled(
                    marker,
                    if sel {
                        bold_on(palette.accent, row_bg)
                    } else {
                        bg_fill(row_bg)
                    },
                ),
                Span::styled(
                    shown,
                    if sel {
                        bold_on(palette.peak, row_bg)
                    } else {
                        on(palette.text, row_bg)
                    },
                ),
                Span::styled(" ".repeat(pad), bg_fill(row_bg)),
            ]);
            frame.render_widget(Paragraph::new(line), row_rect);
            app.layout.overlay_rows.push((row_rect, item_idx));
            item_idx += 1;
            y += 1;
        }
    }

    // Blank spacer before Search group.
    if y < max_y {
        y += 1;
    }

    // Group 2: Search.
    if y < max_y {
        let header = if state.search_loading {
            " Search (searching…)"
        } else {
            " Search"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate(header, inner_w),
                bold_on(palette.muted, bg),
            ))),
            Rect::new(rect.x + 1, y, rect.width - 2, 1),
        );
        y += 1;
    }

    if y < max_y {
        if let Some(err) = &state.search_error {
            // Display Ting's search error verbatim (sanitized).
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(&format!("  {err}"), inner_w),
                    on(palette.err, bg),
                ))),
                Rect::new(rect.x + 1, y, rect.width - 2, 1),
            );
        } else if state.query.trim().is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate("  Type to search file contents", inner_w),
                    on(palette.dim, bg),
                ))),
                Rect::new(rect.x + 1, y, rect.width - 2, 1),
            );
        } else if state.search_hits.is_empty() && !state.search_loading {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate("  No search matches", inner_w),
                    on(palette.dim, bg),
                ))),
                Rect::new(rect.x + 1, y, rect.width - 2, 1),
            );
        } else {
            for hit in &state.search_hits {
                if y >= max_y {
                    break;
                }
                let row_rect = Rect::new(rect.x + 1, y, rect.width - 2, 1);
                let sel = item_idx == state.selected;
                let row_bg = if sel { palette.panel_hi } else { bg };
                let marker = if sel { "› " } else { "  " };
                let path_budget = (inner_w / 2).max(12);
                let path_shown = truncate(&hit.path, path_budget);
                let path_w = width(&path_shown);
                let excerpt_budget = inner_w.saturating_sub(2 + path_w + 3);
                let excerpt_shown = if !hit.excerpt.is_empty() && excerpt_budget >= 4 {
                    truncate(&hit.excerpt, excerpt_budget)
                } else {
                    String::new()
                };
                let used = 2
                    + path_w
                    + if excerpt_shown.is_empty() {
                        0
                    } else {
                        2 + width(&excerpt_shown)
                    };
                let pad = inner_w.saturating_sub(used);

                let mut spans = vec![
                    Span::styled(
                        marker,
                        if sel {
                            bold_on(palette.accent, row_bg)
                        } else {
                            bg_fill(row_bg)
                        },
                    ),
                    Span::styled(
                        path_shown,
                        if sel {
                            bold_on(palette.peak, row_bg)
                        } else {
                            on(palette.text, row_bg)
                        },
                    ),
                ];
                if !excerpt_shown.is_empty() {
                    spans.push(Span::styled("  ", bg_fill(row_bg)));
                    spans.push(Span::styled(excerpt_shown, on(palette.muted, row_bg)));
                }
                if pad > 0 {
                    spans.push(Span::styled(" ".repeat(pad), bg_fill(row_bg)));
                }
                frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
                app.layout.overlay_rows.push((row_rect, item_idx));
                item_idx += 1;
                y += 1;
            }
        }
    }
}

fn draw_register(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    form: &RegisterForm,
    palette: &Palette,
) {
    let rect = centered(area, 60, 12);
    app.layout.overlay_area = Some(rect);
    app.layout.overlay_rows.clear();
    draw_panel_shell(
        frame,
        rect,
        "Register human identity",
        "Esc read-only",
        palette,
    );
    if rect.height < 8 || rect.width < 20 {
        return;
    }

    let bg = palette.panel;
    let inner_w = rect.width.saturating_sub(4) as usize;
    let x = rect.x + 2;
    let w = rect.width - 4;

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(
                "No profile exists for this identity yet. Register to join and send.",
                inner_w,
            ),
            on(palette.muted, bg),
        ))),
        Rect::new(x, rect.y + 2, w, 1),
    );

    // Name field (required).
    let name_focused = form.field == RegisterField::Name;
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Name (required)",
            if name_focused {
                bold_on(palette.peak, bg)
            } else {
                on(palette.muted, bg)
            },
        ))),
        Rect::new(x, rect.y + 4, w, 1),
    );
    let name_rect = Rect::new(x, rect.y + 5, w, 1);
    let name_bg = if name_focused {
        palette.user_bg
    } else {
        palette.canvas
    };
    frame.render_widget(Block::default().style(on(palette.text, name_bg)), name_rect);
    let name_shown = truncate(&form.name, inner_w.saturating_sub(2));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {name_shown}"),
            on(palette.text, name_bg),
        ))),
        name_rect,
    );

    // Description field (optional).
    let desc_focused = form.field == RegisterField::Description;
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Description (optional)",
            if desc_focused {
                bold_on(palette.peak, bg)
            } else {
                on(palette.muted, bg)
            },
        ))),
        Rect::new(x, rect.y + 7, w, 1),
    );
    let desc_rect = Rect::new(x, rect.y + 8, w, 1);
    let desc_bg = if desc_focused {
        palette.user_bg
    } else {
        palette.canvas
    };
    frame.render_widget(Block::default().style(on(palette.text, desc_bg)), desc_rect);
    let desc_shown = truncate(&form.description, inner_w.saturating_sub(2));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {desc_shown}"),
            on(palette.text, desc_bg),
        ))),
        desc_rect,
    );

    if !form.submitting {
        let (target_rect, shown_text) = if name_focused {
            (name_rect, &name_shown)
        } else {
            (desc_rect, &desc_shown)
        };
        let cx = (width(shown_text) as u16).min(target_rect.width.saturating_sub(2));
        frame.set_cursor_position(Position::new(target_rect.x + 1 + cx, target_rect.y));
    }

    // Status / error / hint row.
    if rect.height >= 11 {
        let (msg, color) = if form.submitting {
            ("Registering…".to_owned(), palette.warn)
        } else if let Some(err) = &form.error {
            (err.clone(), palette.err)
        } else {
            (
                "Tab next field · Enter register · Esc read-only".to_owned(),
                palette.dim,
            )
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate(&msg, inner_w),
                on(color, bg),
            ))),
            Rect::new(x, rect.y + 10, w, 1),
        );
    }
}

fn draw_ting_picker(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    picker: &TingPickerState,
    palette: &Palette,
) {
    let rows_needed = (app.model.tings.len().clamp(1, 12) + 4) as u16;
    let rect = centered(area, 66, rows_needed);
    app.layout.overlay_area = Some(rect);
    app.layout.overlay_rows.clear();
    let hint = if app.active_ting.is_some() {
        "Enter open · Esc close"
    } else {
        "Enter open · q quit"
    };
    draw_panel_shell(frame, rect, "Switch ting", hint, palette);
    if rect.height < 3 || rect.width < 16 {
        return;
    }

    let bg = palette.panel;
    let inner_w = rect.width.saturating_sub(2) as usize;

    if app.model.tings.is_empty() {
        let msg = if app.model.tings_loaded {
            " No live tings found."
        } else {
            " Loading tings…"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate(msg, inner_w),
                on(palette.muted, bg),
            ))),
            Rect::new(rect.x + 1, rect.y + 2, rect.width - 2, 1),
        );
        return;
    }

    let max_visible = rect.height.saturating_sub(3) as usize;
    let start = if picker.selected >= max_visible {
        picker.selected + 1 - max_visible
    } else {
        0
    };

    for (offset, (idx, ting)) in app
        .model
        .tings
        .iter()
        .enumerate()
        .skip(start)
        .take(max_visible)
        .enumerate()
    {
        let y = rect.y + 2 + offset as u16;
        let row_rect = Rect::new(rect.x + 1, y, rect.width - 2, 1);
        let sel = idx == picker.selected;
        let active = app.active_ting.as_deref() == Some(ting.id.as_str());
        let row_bg = if sel { palette.panel_hi } else { bg };
        let marker = if sel {
            "› "
        } else if active {
            "• "
        } else {
            "  "
        };

        let handle = ting.handle();
        let mut detail = String::new();
        if !ting.title.is_empty() {
            detail.push_str(&ting.title);
        }
        if !ting.description.is_empty() {
            if !detail.is_empty() {
                detail.push_str(" — ");
            }
            detail.push_str(&ting.description);
        }

        let handle_shown = truncate(handle, (inner_w / 3).max(10));
        let handle_w = width(&handle_shown);
        let detail_budget = inner_w.saturating_sub(2 + handle_w + 2);
        let detail_shown = if !detail.is_empty() && detail_budget >= 4 {
            truncate(&detail, detail_budget)
        } else {
            String::new()
        };
        let used = 2
            + handle_w
            + if detail_shown.is_empty() {
                0
            } else {
                2 + width(&detail_shown)
            };
        let pad = inner_w.saturating_sub(used);

        let mut spans = vec![
            Span::styled(
                marker,
                if sel {
                    bold_on(palette.accent, row_bg)
                } else if active {
                    on(palette.ok, row_bg)
                } else {
                    bg_fill(row_bg)
                },
            ),
            Span::styled(
                handle_shown,
                if sel {
                    bold_on(palette.peak, row_bg)
                } else {
                    bold_on(palette.text, row_bg)
                },
            ),
        ];
        if !detail_shown.is_empty() {
            spans.push(Span::styled("  ", bg_fill(row_bg)));
            spans.push(Span::styled(detail_shown, on(palette.muted, row_bg)));
        }
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg_fill(row_bg)));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
        app.layout.overlay_rows.push((row_rect, idx));
    }
}

fn draw_help(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    const ROWS: &[(&str, &str)] = &[
        ("Tab", "Move between tree and canvas"),
        ("↑ ↓  j k", "Tree: move · File: scroll · Composer: lines"),
        ("→ l  ← h", "Tree: expand/first child · collapse/parent"),
        ("Enter", "Tree: open node · Composer: send message"),
        ("Ctrl+J / Shift+Enter", "Composer: insert newline"),
        (
            "Shift+← / Shift+→",
            "Show Chat / File ([ ] outside text fields)",
        ),
        ("Ctrl+P  or  /", "Quick open (Names and Search)"),
        (
            "PgUp PgDn  Ctrl+U/D",
            "Scroll canvas (works inside composer)",
        ),
        ("Home / End", "Tree & File: top/bottom · Composer: line"),
        ("Ctrl+Home / Ctrl+End", "Chat: oldest loaded / newest"),
        ("Ctrl+T", "Switch ting"),
        ("Esc", "Close overlay or return to tree"),
        ("?  or  F1", "Toggle this help"),
        ("q  /  Ctrl+C", "Quit (q in tree, Ctrl+C anywhere)"),
        (
            "Mouse",
            "Wheel scrolls · Click selects, folds, switches view",
        ),
    ];

    let rect = centered(area, 74, (ROWS.len() + 4) as u16);
    app.layout.overlay_area = Some(rect);
    app.layout.overlay_rows.clear();
    draw_panel_shell(frame, rect, "Keys", "Esc / ? / F1 close", palette);
    if rect.height < 4 || rect.width < 20 {
        return;
    }

    let bg = palette.panel;
    let inner_w = rect.width.saturating_sub(4) as usize;
    let key_col = 22usize.min(inner_w / 2);
    let desc_w = inner_w.saturating_sub(key_col + 2);

    for (i, (k, desc)) in ROWS.iter().enumerate() {
        let y = rect.y + 2 + i as u16;
        if y >= rect.y + rect.height.saturating_sub(1) {
            break;
        }
        let k_shown = truncate(k, key_col);
        let k_pad = key_col.saturating_sub(width(&k_shown));
        let line = Line::from(vec![
            Span::styled("  ", bg_fill(bg)),
            Span::styled(k_shown, bold_on(palette.code, bg)),
            Span::styled(" ".repeat(k_pad + 2), bg_fill(bg)),
            Span::styled(truncate(desc, desc_w), on(palette.soft, bg)),
        ]);
        frame.render_widget(Paragraph::new(line), Rect::new(rect.x, y, rect.width, 1));
    }
}
