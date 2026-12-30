//! UI rendering for `ting tui`. Draws purely from `App` state and a `Palette`
//! into a caller-provided `Rect` (never assumes it owns the full terminal).

pub mod chat;
pub mod file;
pub mod overlay;
pub mod tree;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use crate::tui::app::{App, ConnectionState, Focus, MIN_HEIGHT, MIN_WIDTH, WIDE_BREAKPOINT};
use crate::tui::net::LeaseStatus;
use crate::tui::text::{truncate, width};
use crate::tui::theme::*;

/// Draw the entire TUI into `area` using `palette`.
pub fn draw(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    app.on_resize(area.width, area.height);
    app.composer.set_palette(*palette);
    app.layout.clear();

    // Paint the whole canvas explicitly so nothing depends on terminal defaults.
    frame.render_widget(
        Block::default().style(on(palette.text, palette.canvas)),
        area,
    );

    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        draw_too_small(frame, area, palette);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    draw_top_bar(frame, chunks[0], app, palette);

    if area.width >= WIDE_BREAKPOINT {
        let tree_w = (area.width / 3).clamp(28, 48);
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(tree_w),
                Constraint::Length(1),
                Constraint::Min(1),
            ])
            .split(chunks[1]);
        app.layout.tree_area = panes[0];
        app.layout.canvas_area = panes[2];
        tree::draw_tree(frame, panes[0], app, palette);
        draw_vertical_rule(frame, panes[1], palette);
        chat::draw_canvas(frame, panes[2], app, palette);
    } else {
        match app.focus {
            Focus::Tree => {
                app.layout.tree_area = chunks[1];
                tree::draw_tree(frame, chunks[1], app, palette);
            }
            Focus::Canvas => {
                app.layout.canvas_area = chunks[1];
                chat::draw_canvas(frame, chunks[1], app, palette);
            }
        }
    }

    // chunks[2] is the blank canvas row separating the panes/composer from the bottom hint line.
    draw_status_bar(frame, chunks[3], app, palette);
    overlay::draw_overlay(frame, area, app, palette);
}

fn draw_too_small(frame: &mut Frame, area: Rect, palette: &Palette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let msg1 = truncate("Terminal too small", area.width as usize);
    let msg2 = truncate(
        &format!(
            "{}×{} (need {}×{})",
            area.width, area.height, MIN_WIDTH, MIN_HEIGHT
        ),
        area.width as usize,
    );
    let y = area.y + area.height.saturating_sub(2) / 2;
    let r1 = Rect::new(area.x, y, area.width, 1);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(msg1, bold(palette.text))))
            .alignment(ratatui::layout::Alignment::Center),
        r1,
    );
    if y + 1 < area.y + area.height {
        let r2 = Rect::new(area.x, y + 1, area.width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg2, fg(palette.muted))))
                .alignment(ratatui::layout::Alignment::Center),
            r2,
        );
    }
}

fn draw_top_bar(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let bg = palette.panel;
    frame.render_widget(Block::default().style(on(palette.text, bg)), area);
    if area.width < 4 {
        return;
    }

    let (handle, title) = app.active_ting_label();
    let online = app.model.online_count();
    let identity = app.identity_label();

    let right_text = if app.model.actors_loaded {
        format!("{online} online · {identity}")
    } else {
        identity
    };

    let avail = area.width as usize;
    let right_w = width(&right_text).min(avail.saturating_sub(4));
    let right_shown = truncate(&right_text, right_w);
    let right_actual_w = width(&right_shown);

    // Reserve 1 leading space, 1 trailing space, and at least 2 spaces between left and right.
    let left_budget = avail.saturating_sub(right_actual_w + 4);
    let handle_shown = truncate(handle, left_budget);
    let handle_w = width(&handle_shown);

    let title_budget = left_budget.saturating_sub(handle_w + 2);
    let title_shown = if !title.is_empty() && title_budget >= 4 {
        truncate(title, title_budget)
    } else {
        String::new()
    };

    let handle_style = if app.focus == Focus::Tree && app.header_selected {
        bold_on(palette.peak, palette.panel_hi)
    } else {
        bold_on(palette.peak, bg)
    };
    let mut spans = vec![
        Span::styled(" ", bg_fill(bg)),
        Span::styled(handle_shown, handle_style),
    ];
    let mut used = 1 + handle_w;
    if !title_shown.is_empty() {
        spans.push(Span::styled("  ", bg_fill(bg)));
        used += 2 + width(&title_shown);
        spans.push(Span::styled(title_shown, on(palette.muted, bg)));
    }

    let pad = avail.saturating_sub(used + right_actual_w + 1);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bg_fill(bg)));
    }
    spans.push(Span::styled(right_shown, on(palette.soft, bg)));
    spans.push(Span::styled(" ", bg_fill(bg)));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_vertical_rule(frame: &mut Frame, area: Rect, palette: &Palette) {
    let style = on(palette.panel_hi, palette.canvas);
    let buf = frame.buffer_mut();
    for y in area.y..area.y + area.height {
        if let Some(cell) = buf.cell_mut((area.x, y)) {
            cell.set_symbol("│").set_style(style);
        }
    }
}

fn draw_status_bar(frame: &mut Frame, area: Rect, app: &App, palette: &Palette) {
    let bg = palette.canvas;
    frame.render_widget(Block::default().style(on(palette.muted, bg)), area);
    if area.width < 4 {
        return;
    }

    let (status_label, status_color) = match &app.connection {
        ConnectionState::Connecting => (Some("connecting…"), palette.muted),
        ConnectionState::Reconnecting { .. } => (Some("reconnecting"), palette.warn),
        ConnectionState::Fatal(_) => (Some("stopped"), palette.err),
        ConnectionState::Live => match &app.lease {
            Some(LeaseStatus::Conflict) => (Some("lease held elsewhere"), palette.warn),
            _ => (None, palette.ok),
        },
    };

    let avail = area.width as usize;
    let right_w = status_label.map(width).unwrap_or(0);
    let left_budget = if right_w > 0 {
        avail.saturating_sub(right_w + 4)
    } else {
        avail.saturating_sub(2)
    };

    let (left_text, hints_color) = if matches!(app.connection, ConnectionState::Fatal(_)) {
        (app.status_hints(), palette.err)
    } else if let Some((msg, is_err)) = app.active_notice() {
        (
            msg.to_owned(),
            if is_err { palette.err } else { palette.warn },
        )
    } else {
        (app.status_hints(), palette.muted)
    };
    let hints = truncate(&left_text, left_budget);
    let hints_w = width(&hints);

    let mut spans = vec![
        Span::styled(" ", bg_fill(bg)),
        Span::styled(hints, on(hints_color, bg)),
    ];
    if let Some(label) = status_label {
        let used = 1 + hints_w;
        let pad = avail.saturating_sub(used + right_w + 1);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg_fill(bg)));
        }
        spans.push(Span::styled(label, on(status_color, bg)));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
