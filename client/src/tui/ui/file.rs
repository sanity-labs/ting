//! File view rendering: Markdown files rendered via `markdown::render`, other
//! inline text files rendered literally with line numbers, and binary or >64 KiB
//! files shown with metadata (kind, size, owner, update time). Preserves scroll
//! across live updates.

use chrono::{Local, TimeZone};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tui::app::App;
use crate::tui::markdown;
use crate::tui::model::{ResourceRow, format_size};
use crate::tui::text::{truncate, width, wrap};
use crate::tui::theme::*;

pub fn draw_file(frame: &mut Frame, area: Rect, app: &mut App, palette: &Palette) {
    if area.width < 4 || area.height == 0 {
        return;
    }

    let viewport_h = area.height as usize;
    app.file_scroll.viewport_height = viewport_h;

    if let Some(err) = &app.model.file.error {
        let msg = truncate(&format!(" ! {err}"), area.width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                on(palette.err, palette.canvas),
            ))),
            Rect::new(area.x, area.y, area.width, 1),
        );
        app.file_scroll.max_scroll = 0;
        app.file_scroll.scroll = 0;
        return;
    }

    let resource = app
        .model
        .file
        .resource
        .as_ref()
        .or_else(|| app.model.find_resource_by_path(&app.canvas_target.path));

    let Some(res) = resource else {
        let msg = if app.model.file.loaded {
            Some(" File no longer exists.")
        } else if app.show_file_loading(std::time::Instant::now()) {
            Some(" Loading file…")
        } else {
            None
        };
        if let Some(msg) = msg {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(msg, area.width as usize),
                    on(palette.muted, palette.canvas),
                ))),
                Rect::new(area.x, area.y, area.width, 1),
            );
        }
        app.file_scroll.max_scroll = 0;
        app.file_scroll.scroll = 0;
        return;
    };

    // Wait for the live file view (`include: ["content"]`) before showing
    // metadata fallback for a file whose content hasn't been fetched yet.
    let known_non_inline =
        res.format.as_deref() == Some("binary") || res.storage.as_deref() == Some("blob");
    if res.content.is_none() && !known_non_inline && !app.model.file.loaded {
        if app.show_file_loading(std::time::Instant::now()) {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(" Loading file…", area.width as usize),
                    on(palette.muted, palette.canvas),
                ))),
                Rect::new(area.x, area.y, area.width, 1),
            );
        }
        app.file_scroll.max_scroll = 0;
        app.file_scroll.scroll = 0;
        return;
    }

    let lines = match &res.content {
        Some(content) if res.is_markdown() => render_markdown_lines(
            content,
            area.width.saturating_sub(2).max(4) as usize,
            palette,
        ),
        Some(content) => render_numbered_text(content, area.width as usize, palette),
        None => render_metadata_lines(res, app, area.width as usize, palette),
    };

    let total = lines.len();
    let max_scroll = total.saturating_sub(viewport_h);
    app.file_scroll.max_scroll = max_scroll;
    app.file_scroll.scroll = app.file_scroll.scroll.min(max_scroll);

    let top = app.file_scroll.scroll;
    let end = (top + viewport_h).min(total);
    for (i, line) in lines[top..end].iter().enumerate() {
        let r = Rect::new(area.x, area.y + i as u16, area.width, 1);
        frame.render_widget(Paragraph::new(line.clone()), r);
    }

    if total > viewport_h && area.width >= 10 {
        let pct = (top * 100).checked_div(max_scroll).unwrap_or(100);
        let badge = format!(" {pct}% ");
        let bw = width(&badge) as u16;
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
                    on(palette.muted, palette.panel),
                ))),
                badge_rect,
            );
        }
    }
}

fn render_markdown_lines(content: &str, content_w: usize, palette: &Palette) -> Vec<Line<'static>> {
    if content.trim().is_empty() {
        return vec![Line::from(Span::styled(
            " (empty file)",
            on(palette.muted, palette.canvas),
        ))];
    }
    let md_lines = markdown::render(content, content_w, palette.text, palette);
    md_lines
        .iter()
        .map(|md_line| {
            let mut spans = vec![Span::styled(" ", bg_fill(palette.canvas))];
            for (text, style) in md_line {
                let st = if style.bg.is_none() {
                    style.bg(col(palette.canvas))
                } else {
                    *style
                };
                spans.push(Span::styled(text.clone(), st));
            }
            Line::from(spans)
        })
        .collect()
}

fn render_numbered_text(content: &str, area_w: usize, palette: &Palette) -> Vec<Line<'static>> {
    if content.is_empty() {
        return vec![Line::from(Span::styled(
            " (empty file)",
            on(palette.muted, palette.canvas),
        ))];
    }
    let raw_lines: Vec<&str> = content.lines().collect();
    let line_count = raw_lines.len().max(1);
    let num_w = line_count.to_string().len().max(2);
    // Gutter: " " + num_w + " │ " => num_w + 4 columns.
    let gutter_w = num_w + 4;
    let body_w = area_w.saturating_sub(gutter_w + 1).max(4);
    let blank_gutter = format!(" {:>num_w$} │ ", "");

    let mut out = Vec::with_capacity(raw_lines.len());
    for (idx, raw) in raw_lines.iter().enumerate() {
        let expanded = raw.replace('\t', "    ");
        let wrapped = wrap(&expanded, body_w);
        for (wi, seg) in wrapped.into_iter().enumerate() {
            let gutter = if wi == 0 {
                format!(" {:>num_w$} │ ", idx + 1)
            } else {
                blank_gutter.clone()
            };
            out.push(Line::from(vec![
                Span::styled(gutter, on(palette.dim, palette.canvas)),
                Span::styled(seg, on(palette.soft, palette.canvas)),
            ]));
        }
    }
    out
}

fn render_metadata_lines(
    res: &ResourceRow,
    app: &App,
    area_w: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let is_binary = res.format.as_deref() == Some("binary");
    let kind_label = if is_binary {
        "Binary file"
    } else if res.storage.as_deref() == Some("blob") {
        "Large text file (exceeds 64 KiB inline limit)"
    } else {
        res.format.as_deref().unwrap_or("File")
    };
    let size_label = res
        .size
        .map(format_size)
        .unwrap_or_else(|| "unknown".to_owned());
    let owner_label = res
        .owner
        .as_deref()
        .map(|id| app.model.actor_name(id).to_owned())
        .unwrap_or_else(|| "unknown".to_owned());
    let updated_label = res
        .updated_ms
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "unknown".to_owned());

    let max_val = area_w.saturating_sub(14).max(8);
    let row = |label: &str, value: &str| {
        Line::from(vec![
            Span::styled(format!(" {label:<10}"), on(palette.muted, palette.canvas)),
            Span::styled(truncate(value, max_val), on(palette.text, palette.canvas)),
        ])
    };

    vec![
        Line::from(Span::styled(
            format!(" {}", truncate(kind_label, area_w.saturating_sub(2))),
            bold_on(palette.peak, palette.canvas),
        )),
        Line::from(""),
        row("Kind", res.format.as_deref().unwrap_or("file")),
        row("Size", &size_label),
        row("Owner", &owner_label),
        row("Updated", &updated_label),
        Line::from(""),
        Line::from(Span::styled(
            truncate(
                " Use `ting cp` to download or inspect this file locally.",
                area_w,
            ),
            on(palette.dim, palette.canvas),
        )),
    ]
}
