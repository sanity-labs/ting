//! Canvas pane rendering: node header with view switcher, active workflow line,
//! Chat message stream with anchor-based scrolling, and the message composer.

use chrono::{Local, NaiveDate, TimeZone};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use crate::tui::app::{App, CanvasView, IdentityMode, ScrollJump};
use crate::tui::markdown;
use crate::tui::model::{ResourceKind, relative_target_label};
use crate::tui::text::{truncate, width, wrap};
use crate::tui::theme::*;

const FIVE_MINUTES_MS: i64 = 5 * 60 * 1000;
const MAX_COMPOSER_ROWS: usize = 6;

pub fn draw_canvas(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    if area.width < 4 || area.height < 2 {
        return;
    }

    let folder_wf_count = if app.canvas_target.kind == ResourceKind::Folder
        && !app.expanded.contains(&app.canvas_target.path)
    {
        app.model
            .folder_workflow_counts
            .get(&app.canvas_target.path)
            .map(|r| r.total())
            .unwrap_or(0)
    } else {
        0
    };
    let has_subline = app.active_workflow().is_some() || folder_wf_count > 0;
    let header_h = if has_subline { 2 } else { 1 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Length(1), // breathing space below header
            Constraint::Min(1),
        ])
        .split(area);

    draw_canvas_header(frame, chunks[0], app, palette);

    match app.canvas_view {
        CanvasView::Chat => draw_chat(frame, chunks[2], app, palette),
        CanvasView::File => super::file::draw_file(frame, chunks[2], app, palette),
    }
}

fn draw_canvas_header(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    let row0 = Rect::new(area.x, area.y, area.width, 1);
    let avail = area.width as usize;

    // Right side: `File   Chat` for files (matching left/right stops in the
    // tree), `Chat` for folders.
    let is_file = app.canvas_target.kind == ResourceKind::File;
    let tabs_w = if is_file { 11 } else { 4 }; // "File   Chat" vs "Chat"
    let path_budget = avail.saturating_sub(tabs_w + 4);
    let path_shown = truncate(&app.canvas_target.path, path_budget);
    let path_w = width(&path_shown);

    let mut spans = vec![
        Span::styled(" ", bg_fill(palette.canvas)),
        Span::styled(path_shown, bold_on(palette.text, palette.canvas)),
    ];

    let gap = avail.saturating_sub(1 + path_w + tabs_w + 1);
    if gap > 0 {
        spans.push(Span::styled(" ".repeat(gap), bg_fill(palette.canvas)));
    }

    let mut cur_x = area.x + (1 + path_w + gap) as u16;
    if is_file {
        if cur_x + 4 <= area.x + area.width {
            app.layout.file_tab = Some(Rect::new(cur_x, area.y, 4, 1));
        }
        let file_style = if app.canvas_view == CanvasView::File {
            bold_on(palette.peak, palette.panel)
        } else {
            on(palette.muted, palette.canvas)
        };
        spans.push(Span::styled("File", file_style));
        spans.push(Span::styled("   ", bg_fill(palette.canvas)));
        cur_x += 7;
    }

    if cur_x + 4 <= area.x + area.width {
        app.layout.chat_tab = Some(Rect::new(cur_x, area.y, 4, 1));
    }
    let chat_style = if app.canvas_view == CanvasView::Chat {
        bold_on(palette.peak, palette.panel)
    } else {
        on(palette.muted, palette.canvas)
    };
    spans.push(Span::styled("Chat", chat_style));
    spans.push(Span::styled(" ", bg_fill(palette.canvas)));
    frame.render_widget(Paragraph::new(Line::from(spans)), row0);

    // Optional second line: active workflow state, assignee and description.
    if area.height >= 2
        && let Some(wf) = app.active_workflow()
    {
        let row1 = Rect::new(area.x, area.y + 1, area.width, 1);
        let glyph = wf.glyph();
        let glyph_color = if wf.is_in_progress() {
            palette.warn
        } else {
            palette.muted
        };
        let assignee = wf
            .assignee
            .as_deref()
            .map(|id| app.model.actor_name(id))
            .unwrap_or("unassigned");
        let mut detail = format!(" {} · {assignee}", wf.state_label());
        if let Some(desc) = &wf.description {
            detail.push_str(" · ");
            detail.push_str(desc);
        }
        let detail_shown = truncate(&detail, avail.saturating_sub(3));
        let line = Line::from(vec![
            Span::styled(" ", bg_fill(palette.canvas)),
            Span::styled(glyph, on(glyph_color, palette.canvas)),
            Span::styled(detail_shown, on(palette.soft, palette.canvas)),
        ]);
        frame.render_widget(Paragraph::new(line), row1);
    } else if area.height >= 2
        && app.canvas_target.kind == ResourceKind::Folder
        && !app.expanded.contains(&app.canvas_target.path)
    {
        let count = app
            .model
            .folder_workflow_counts
            .get(&app.canvas_target.path)
            .map(|r| r.total())
            .unwrap_or(0);
        if count > 0 {
            let row1 = Rect::new(area.x, area.y + 1, area.width, 1);
            let noun = if count == 1 { "workflow" } else { "workflows" };
            let text = truncate(
                &format!(" {count} active {noun} below"),
                avail.saturating_sub(3),
            );
            let line = Line::from(vec![
                Span::styled(" ", bg_fill(palette.canvas)),
                Span::styled("◐", on(palette.warn, palette.canvas)),
                Span::styled(text, on(palette.soft, palette.canvas)),
            ]);
            frame.render_widget(Paragraph::new(line), row1);
        }
    }
}

fn draw_chat(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    if area.width < 4 || area.height < 2 {
        return;
    }

    let inner_w = area.width.saturating_sub(4).max(1) as usize;
    let composer_rows = if app.can_send() {
        let (lines, _) = app.composer.layout(inner_w);
        lines.len().clamp(1, MAX_COMPOSER_ROWS) as u16
    } else {
        1
    };
    let to_preview_h: u16 = if app.can_send()
        && !app.active_recipients.is_empty()
        && area.height >= composer_rows + 3
    {
        1
    } else {
        0
    };
    let picker_h: u16 = if app.composer_active()
        && let Some(ref picker) = app.mention_picker
    {
        let count = app.mention_candidates(&picker.filter).len();
        let wanted = (count.clamp(1, 6)) as u16;
        wanted.min(area.height.saturating_sub(composer_rows + to_preview_h + 2))
    } else {
        0
    };
    let use_half_pad = area.height >= composer_rows + to_preview_h + picker_h + 4;
    let panel_h = if use_half_pad {
        composer_rows + 2
    } else {
        composer_rows
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(picker_h),
            Constraint::Length(to_preview_h),
            Constraint::Length(panel_h),
        ])
        .split(area);

    draw_message_stream(frame, chunks[0], app, palette);
    if picker_h > 0 {
        draw_mention_picker(frame, chunks[1], app, palette);
    }
    if to_preview_h > 0 {
        draw_recipient_preview(frame, chunks[2], app, palette);
    }
    if use_half_pad {
        let half_style = on(palette.panel, palette.canvas);
        let top_row = Rect::new(chunks[3].x, chunks[3].y, chunks[3].width, 1);
        let inner = Rect::new(chunks[3].x, chunks[3].y + 1, chunks[3].width, composer_rows);
        let bot_row = Rect::new(
            chunks[3].x,
            chunks[3].y + 1 + composer_rows,
            chunks[3].width,
            1,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "▄".repeat(top_row.width as usize),
                half_style,
            ))),
            top_row,
        );
        draw_composer(frame, inner, app, palette);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "▀".repeat(bot_row.width as usize),
                half_style,
            ))),
            bot_row,
        );
    } else {
        draw_composer(frame, chunks[3], app, palette);
    }
}

struct StreamLine {
    seq: Option<i64>,
    offset: usize,
    line: Line<'static>,
}

fn draw_message_stream(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let viewport_h = area.height as usize;
    app.chat_scroll.viewport_height = viewport_h;

    if let Some(err) = &app.model.chat.error {
        let msg = truncate(&format!(" ! {err}"), area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                on(palette.err, palette.canvas),
            ))),
            Rect::new(area.x, area.y, area.width, 1),
        );
        return;
    }

    if !app.model.chat.loaded && app.model.chat.messages.is_empty() {
        if app.show_chat_loading(std::time::Instant::now()) {
            let msg = truncate(" Loading messages…", area.width as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    msg,
                    on(palette.muted, palette.canvas),
                ))),
                Rect::new(area.x, area.y, area.width, 1),
            );
        }
        return;
    }

    if app.model.chat.messages.is_empty() {
        let msg = truncate(" No messages yet.", area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                on(palette.muted, palette.canvas),
            ))),
            Rect::new(area.x, area.y, area.width, 1),
        );
        return;
    }

    let content_w = area.width.saturating_sub(2).max(4) as usize;
    let mut lines: Vec<StreamLine> = Vec::new();

    if app.model.chat.loading_older {
        lines.push(StreamLine {
            seq: None,
            offset: 0,
            line: Line::from(Span::styled(
                " Loading older messages…",
                on(palette.muted, palette.canvas),
            )),
        });
    } else if app.model.chat.more_older {
        lines.push(StreamLine {
            seq: None,
            offset: 0,
            line: Line::from(Span::styled(
                " ↑ Scroll up for older messages",
                on(palette.dim, palette.canvas),
            )),
        });
    }

    let is_folder = app.canvas_target.kind == ResourceKind::Folder;
    let folder_path = app.canvas_target.path.clone();

    let mut prev_day: Option<NaiveDate> = None;
    let mut prev_sender: Option<&str> = None;
    let mut prev_ms: i64 = 0;
    let mut prev_rel: Option<String> = None;
    let mut prev_to: Option<&[String]> = None;

    for msg in &app.model.chat.messages {
        let (day, clock) = format_local_time(msg.created_ms);
        if let Some(d) = day {
            if let Some(pd) = prev_day
                && pd != d
            {
                lines.push(StreamLine {
                    seq: Some(msg.seq),
                    offset: 0,
                    line: date_divider_line(d, content_w, palette),
                });
            }
            prev_day = Some(d);
        }

        let rel_target = if is_folder {
            relative_target_label(&folder_path, msg)
        } else {
            None
        };

        let same_group = prev_sender == Some(msg.sender.as_str())
            && (msg.created_ms - prev_ms).abs() <= FIVE_MINUTES_MS
            && prev_rel == rel_target
            && prev_to == Some(msg.to.as_slice())
            && prev_day == day;

        let mut msg_offset = 0usize;
        if !same_group {
            if !lines.is_empty() {
                lines.push(StreamLine {
                    seq: Some(msg.seq),
                    offset: msg_offset,
                    line: Line::from(""),
                });
                msg_offset += 1;
            }

            let own_id = app.own_actor_id();
            let is_own = own_id.is_some_and(|me| msg.sender == me);
            let sender = msg.display_sender(&app.model.actors);
            let sender_color = if is_own {
                palette.self_sender
            } else {
                palette.accent
            };
            let mut hspans = vec![
                Span::styled(" ", bg_fill(palette.canvas)),
                Span::styled(sender.to_owned(), bold_on(sender_color, palette.canvas)),
            ];
            if !msg.to.is_empty() {
                let recipients: Vec<&str> = msg
                    .to
                    .iter()
                    .map(|id| {
                        if own_id == Some(id.as_str()) {
                            "you"
                        } else {
                            app.model.actor_name(id)
                        }
                    })
                    .collect();
                hspans.push(Span::styled(
                    format!(" → {}", recipients.join(", ")),
                    on(palette.soft, palette.canvas),
                ));
            }
            hspans.push(Span::styled(
                format!("  {clock}"),
                on(palette.muted, palette.canvas),
            ));
            if let Some(rel) = &rel_target {
                hspans.push(Span::styled(
                    format!("  {rel}"),
                    on(palette.muted, palette.canvas),
                ));
            }
            lines.push(StreamLine {
                seq: Some(msg.seq),
                offset: msg_offset,
                line: Line::from(hspans),
            });
            msg_offset += 1;
        }

        // Reply context line.
        if let Some(reply_ref) = &msg.reply_to {
            let reply_text = format_reply_line(reply_ref, app, content_w);
            lines.push(StreamLine {
                seq: Some(msg.seq),
                offset: msg_offset,
                line: Line::from(vec![
                    Span::styled(" ", bg_fill(palette.canvas)),
                    Span::styled(reply_text, on(palette.muted, palette.canvas)),
                ]),
            });
            msg_offset += 1;
        }

        // TLDR lines.
        let tldr_style = if msg.body.is_some() {
            bold_on(palette.text, palette.canvas)
        } else {
            on(palette.text, palette.canvas)
        };
        for l in wrap(&msg.tldr, content_w) {
            lines.push(StreamLine {
                seq: Some(msg.seq),
                offset: msg_offset,
                line: Line::from(vec![
                    Span::styled(" ", bg_fill(palette.canvas)),
                    Span::styled(l, tldr_style),
                ]),
            });
            msg_offset += 1;
        }

        // Markdown body.
        if let Some(body) = &msg.body {
            let md_lines = markdown::render(body, content_w, palette.soft, palette);
            for md_line in md_lines.iter() {
                let mut spans = vec![Span::styled(" ", bg_fill(palette.canvas))];
                for (text, style) in md_line {
                    let st = if style.bg.is_none() {
                        style.bg(col(palette.canvas))
                    } else {
                        *style
                    };
                    spans.push(Span::styled(text.clone(), st));
                }
                lines.push(StreamLine {
                    seq: Some(msg.seq),
                    offset: msg_offset,
                    line: Line::from(spans),
                });
                msg_offset += 1;
            }
        }

        prev_sender = Some(msg.sender.as_str());
        prev_ms = msg.created_ms;
        prev_rel = rel_target;
        prev_to = Some(msg.to.as_slice());
    }

    // Leave one empty line between the last message and the composer when scrolled to the bottom.
    if !app.model.chat.messages.is_empty() {
        lines.push(StreamLine {
            seq: None,
            offset: 0,
            line: Line::from(""),
        });
    }

    // Resolve anchor-based scroll offset.
    // While a reset snapshot is still paging older history back to a saved
    // anchor above the oldest loaded message, do not overwrite or clear the
    // anchor unless the user explicitly scrolls or jumps.
    let awaiting_anchor = !app.chat_scroll.follow_bottom
        && app.model.chat.more_older
        && app
            .chat_scroll
            .anchor
            .is_some_and(|(a_seq, _)| app.model.chat.oldest_seq().is_some_and(|old| a_seq < old));
    let user_scrolled = app.chat_scroll.jump.is_some() || app.chat_scroll.pending_delta != 0;
    let preserve_anchor = awaiting_anchor && !user_scrolled;

    let total = lines.len();
    let max_top = total.saturating_sub(viewport_h);
    let top = if total <= viewport_h {
        if !preserve_anchor {
            app.chat_scroll.follow_bottom = true;
            app.chat_scroll.has_new_below = false;
            app.chat_scroll.anchor = None;
        }
        app.chat_scroll.pending_delta = 0;
        app.chat_scroll.jump = None;
        app.chat_scroll.near_top = true;
        0
    } else {
        let mut base_top = match app.chat_scroll.jump.take() {
            Some(ScrollJump::Bottom) => {
                app.chat_scroll.follow_bottom = true;
                app.chat_scroll.has_new_below = false;
                max_top
            }
            None => {
                if app.chat_scroll.follow_bottom {
                    max_top
                } else if let Some((a_seq, a_off)) = app.chat_scroll.anchor {
                    resolve_anchor(&lines, a_seq, a_off).min(max_top)
                } else {
                    max_top
                }
            }
        };

        let delta = std::mem::take(&mut app.chat_scroll.pending_delta);
        if delta < 0 {
            base_top = base_top.saturating_sub((-delta) as usize);
        } else if delta > 0 {
            base_top = base_top.saturating_add(delta as usize).min(max_top);
        }

        if !preserve_anchor {
            if base_top >= max_top {
                app.chat_scroll.follow_bottom = true;
                app.chat_scroll.has_new_below = false;
                app.chat_scroll.anchor = None;
            } else {
                app.chat_scroll.follow_bottom = false;
                app.chat_scroll.anchor = anchor_at(&lines, base_top);
            }
        }
        app.chat_scroll.near_top = base_top <= 3;
        base_top
    };

    let visible_end = (top + viewport_h).min(total);
    for (i, item) in lines[top..visible_end].iter().enumerate() {
        let r = Rect::new(area.x, area.y + i as u16, area.width, 1);
        frame.render_widget(Paragraph::new(item.line.clone()), r);
    }

    // Scrolled-back badge in the bottom-right corner of the stream: `↓` or `↓ new`.
    if !app.chat_scroll.follow_bottom && area.width >= 8 {
        let (badge, color) = if app.chat_scroll.has_new_below {
            (" ↓ new ", palette.accent)
        } else {
            (" ↓ ", palette.muted)
        };
        let bw = width(badge) as u16;
        if bw < area.width {
            let badge_rect = Rect::new(
                area.x + area.width - bw - 1,
                area.y + area.height - 1,
                bw,
                1,
            );
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    badge,
                    bold_on(color, palette.panel),
                ))),
                badge_rect,
            );
        }
    }
}

fn draw_recipient_preview(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let max_w = area.width as usize;
    let names: Vec<String> = app
        .active_recipients
        .iter()
        .map(|r| app.recipient_label(r))
        .collect();
    let prefix = format!(" To {} · ", app.canvas_target.path);
    let hint = " · Backspace at start removes";
    let full = format!("{prefix}{}", names.join(", "));
    let label = if width(&full) + width(hint) <= max_w {
        format!("{full}{hint}")
    } else if width(&full) <= max_w {
        full
    } else {
        // Fit as many recipient names as possible and show ` +N` for the rest.
        let mut shown = prefix.clone();
        let mut fitted = 0usize;
        for (i, name) in names.iter().enumerate() {
            let remaining = names.len() - (i + 1);
            let sep = if i == 0 { "" } else { ", " };
            let suffix = if remaining > 0 {
                format!(" +{remaining}")
            } else {
                String::new()
            };
            let candidate = format!("{shown}{sep}{name}{suffix}");
            if width(&candidate) <= max_w {
                shown.push_str(sep);
                shown.push_str(name);
                fitted += 1;
            } else {
                break;
            }
        }
        let omitted = names.len().saturating_sub(fitted);
        if omitted > 0 {
            if fitted == 0 {
                truncate(&format!("{prefix}+{omitted}"), max_w)
            } else {
                format!("{shown} +{omitted}")
            }
        } else {
            truncate(&shown, max_w)
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            label,
            on(palette.soft, palette.canvas),
        ))),
        area,
    );
}

fn draw_mention_picker(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let Some(ref picker) = app.mention_picker else {
        return;
    };
    let bg = palette.panel;
    frame.render_widget(Block::default().style(on(palette.text, bg)), area);
    let candidates = app.mention_candidates(&picker.filter);
    if candidates.is_empty() {
        let shown = truncate(" No matching actors", area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(shown, on(palette.muted, bg)))),
            Rect::new(area.x, area.y, area.width, 1),
        );
        return;
    }
    let visible_h = area.height as usize;
    let start = if picker.selected >= visible_h {
        picker.selected + 1 - visible_h
    } else {
        0
    };
    let max_w = area.width as usize;
    for (row_i, actor) in candidates.iter().skip(start).take(visible_h).enumerate() {
        let idx = start + row_i;
        let sel = idx == picker.selected;
        let row_bg = if sel { palette.panel_hi } else { bg };
        let dot = if actor.connected { "● " } else { "○ " };
        let dot_col = if actor.connected {
            palette.ok
        } else {
            palette.muted
        };
        let label = if app.has_duplicate_actor_name(&actor.name) {
            let short: String = actor.id.chars().take(7).collect();
            format!("{} ({short})", actor.name)
        } else {
            actor.name.clone()
        };
        let name_style = if sel {
            bold_on(palette.peak, row_bg)
        } else {
            on(palette.text, row_bg)
        };
        let mut spans = vec![
            Span::styled(" ", bg_fill(row_bg)),
            Span::styled(dot, on(dot_col, row_bg)),
            Span::styled(label.clone(), name_style),
        ];
        let mut used = 1 + width(dot) + width(&label);
        if let Some(desc) = &actor.description {
            let budget = max_w.saturating_sub(used + 3);
            if budget > 2 {
                let d = truncate(desc, budget);
                used += 2 + width(&d);
                spans.push(Span::styled("  ", bg_fill(row_bg)));
                spans.push(Span::styled(d, on(palette.muted, row_bg)));
            }
        }
        let pad = max_w.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg_fill(row_bg)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, area.y + row_i as u16, area.width, 1),
        );
    }
}

fn draw_composer(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let bg = palette.panel;
    frame.render_widget(Block::default().style(on(palette.text, bg)), area);

    if !app.can_send() {
        let msg = match &app.identity {
            IdentityMode::Checking => " Connecting…",
            _ if app.has_identity => " Read-only · not registered",
            _ => " Read-only · set TING_IDENTITY to join",
        };
        let shown = truncate(msg, area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(shown, on(palette.muted, bg)))),
            area,
        );
        return;
    }

    let active = app.composer_active();
    let bar_color = if active {
        palette.accent
    } else {
        palette.muted
    };
    let inner_w = area.width.saturating_sub(4).max(1) as usize;
    let (rows, (cur_row, cur_col)) = app.composer.layout(inner_w);
    let visible_h = area.height as usize;

    // Keep the cursor row inside the visible slice when the draft exceeds 6 rows.
    let scroll_row = if cur_row >= visible_h {
        cur_row + 1 - visible_h
    } else {
        0
    };

    if app.composer.text.is_empty() {
        let placeholder = truncate(&app.composer_placeholder(), inner_w);
        let line = Line::from(vec![
            Span::styled(" ▎ ", on(bar_color, bg)),
            Span::styled(placeholder, on(palette.muted, bg)),
        ]);
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if active {
            frame.set_cursor_position(Position::new(area.x + 3, area.y));
        }
        return;
    }

    for i in 0..visible_h {
        let r = Rect::new(area.x, area.y + i as u16, area.width, 1);
        let text = rows.get(scroll_row + i).map(String::as_str).unwrap_or("");
        let line = Line::from(vec![
            Span::styled(" ▎ ", on(bar_color, bg)),
            Span::styled(text.to_owned(), on(palette.text, bg)),
        ]);
        frame.render_widget(Paragraph::new(line), r);
    }

    if active {
        let vy = cur_row
            .saturating_sub(scroll_row)
            .min(visible_h.saturating_sub(1));
        let vx = (cur_col as u16).min(inner_w as u16);
        frame.set_cursor_position(Position::new(area.x + 3 + vx, area.y + vy as u16));
    }
}

fn format_local_time(ms: i64) -> (Option<NaiveDate>, String) {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => (Some(dt.date_naive()), dt.format("%H:%M").to_string()),
        None => (None, "--:--".to_owned()),
    }
}

fn date_divider_line(day: NaiveDate, content_w: usize, palette: &Palette) -> Line<'static> {
    let label = format!(" {} ", day.format("%Y-%m-%d"));
    let lw = width(&label);
    let rule_total = content_w.saturating_sub(lw);
    let left = rule_total / 2;
    let right = rule_total.saturating_sub(left);
    Line::from(vec![
        Span::styled(" ", bg_fill(palette.canvas)),
        Span::styled("─".repeat(left), on(palette.panel_hi, palette.canvas)),
        Span::styled(label, on(palette.dim, palette.canvas)),
        Span::styled("─".repeat(right), on(palette.panel_hi, palette.canvas)),
    ])
}

fn format_reply_line(reply_ref: &str, app: &App, content_w: usize) -> String {
    let text = if let Some(orig) = app.model.chat.find_by_reply_ref(reply_ref) {
        let who = orig.display_sender(&app.model.actors);
        format!("↳ {who}: {}", orig.tldr)
    } else {
        let short = reply_ref
            .split_once('.')
            .map(|(_, id)| id)
            .unwrap_or(reply_ref);
        format!("↳ reply to {short}")
    };
    truncate(&text, content_w)
}

fn resolve_anchor(lines: &[StreamLine], target_seq: i64, target_offset: usize) -> usize {
    if let Some(pos) = lines
        .iter()
        .position(|l| l.seq == Some(target_seq) && l.offset == target_offset)
    {
        return pos;
    }
    if let Some(pos) = lines.iter().position(|l| l.seq == Some(target_seq)) {
        return pos;
    }
    if let Some(pos) = lines
        .iter()
        .position(|l| l.seq.is_some_and(|s| s > target_seq))
    {
        return pos;
    }
    lines.len().saturating_sub(1)
}

fn anchor_at(lines: &[StreamLine], idx: usize) -> Option<(i64, usize)> {
    if let Some(l) = lines.get(idx)
        && let Some(seq) = l.seq
    {
        return Some((seq, l.offset));
    }
    for l in lines.iter().skip(idx) {
        if let Some(seq) = l.seq {
            return Some((seq, l.offset));
        }
    }
    None
}
