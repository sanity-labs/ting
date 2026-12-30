//! Rendered-buffer tests using Ratatui's `TestBackend` (matching Spinor's TUI
//! testing style). Covers 120×40, 80×24, 50×16 and too-small sizes in both
//! dark and light palettes.

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use serde_json::json;
use std::time::{Duration, Instant};

use crate::tui::app::{App, CanvasView, Focus};
use crate::tui::net::{IdentityCheck, LeaseStatus, NetEvent};
use crate::tui::overlays::Overlay;
use crate::tui::theme::Palette;
use crate::tui::ui;

pub fn render(app: &mut App, palette: &Palette, w: u16, h: u16) -> Buffer {
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| {
            let area = frame.area();
            ui::draw(frame, area, app, palette);
        })
        .expect("draw");
    terminal.backend().buffer().clone()
}

pub fn lines_of(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    let mut out = Vec::with_capacity(area.height as usize);
    for y in 0..area.height {
        let mut s = String::new();
        for x in 0..area.width {
            s.push_str(buf[(x, y)].symbol());
        }
        out.push(s.trim_end().to_owned());
    }
    out
}

fn seeded_app(registered: bool) -> App {
    let mut app = App::new(registered, Some("t-61tyx".into()));
    if registered {
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-simen".into(),
            name: "Simen".into(),
        }));
        app.apply_net_event(NetEvent::LeaseState(LeaseStatus::Held));
    }
    let batch = json!([
        {
            "view": "tings",
            "snapshot": [{
                "id": "t-61tyx",
                "slug": "release-review",
                "title": "Release review",
                "state": "live",
                "joined": true
            }],
            "more": false
        },
        {
            "view": "actors",
            "snapshot": [
                {"id": "iam-bea", "name": "Bea", "kind": "agent", "connected": true},
                {"id": "iam-luca", "name": "Luca", "kind": "agent", "connected": true},
                {"id": "iam-simen", "name": "Simen", "kind": "human", "connected": true}
            ],
            "more": false
        },
        {
            "view": "workflows",
            "snapshot": [
                {
                    "id": "wf-1",
                    "resource": "res-review",
                    "path": "/design/review.md",
                    "state": "in-progress",
                    "assignee": "iam-luca",
                    "description": "Check the examples",
                    "type": "task"
                },
                {
                    "id": "wf-2",
                    "resource": "res-notes",
                    "path": "/design/notes.md",
                    "state": "pending",
                    "assignee": null,
                    "description": "Draft notes",
                    "type": "task"
                }
            ],
            "more": false
        },
        {
            "view": "root",
            "snapshot": [{
                "id": "res-root",
                "path": "/",
                "kind": "folder",
                "children": 2,
                "messages": {"count": 1, "latest_ms": 1_798_640_173_112i64, "seq": 13},
                "workflow": null
            }],
            "more": false
        },
        {
            "view": "folder:/",
            "snapshot": [
                {
                    "id": "res-design",
                    "path": "/design",
                    "kind": "folder",
                    "children": 2,
                    "messages": {"count": 4},
                    "workflow": null
                },
                {
                    "id": "res-readme",
                    "path": "/README.md",
                    "kind": "file",
                    "messages": {"count": 0},
                    "workflow": null
                }
            ],
            "more": false
        },
        {
            "view": "folder:/design",
            "snapshot": [
                {
                    "id": "res-review",
                    "path": "/design/review.md",
                    "kind": "file",
                    "messages": {"count": 12},
                    "workflow": {
                        "id": "wf-1",
                        "resource": "res-review",
                        "path": "/design/review.md",
                        "state": "in-progress",
                        "assignee": "iam-luca",
                        "description": "Check the examples",
                        "type": "task"
                    }
                },
                {
                    "id": "res-notes",
                    "path": "/design/notes.md",
                    "kind": "file",
                    "messages": {"count": 0},
                    "workflow": {
                        "id": "wf-2",
                        "resource": "res-notes",
                        "path": "/design/notes.md",
                        "state": "pending",
                        "assignee": null,
                        "description": "Draft notes",
                        "type": "task"
                    }
                }
            ],
            "more": false
        },
        {
            "view": "chat:root:self",
            "snapshot": [
                {
                    "id": "msg-1",
                    "reference": "t-61tyx.msg-1",
                    "seq": 10,
                    "sender": "iam-bea",
                    "sender_name": "Bea",
                    "created_ms": 1_798_550_000_000i64,
                    "tldr": "Initial draft uploaded",
                    "body": "Please check **section 2**.",
                    "resources": [{"id": "res-review", "reference": "t-61tyx:/design/review.md"}],
                    "to": []
                },
                {
                    "id": "msg-2",
                    "reference": "t-61tyx.msg-2",
                    "seq": 11,
                    "sender": "iam-luca",
                    "sender_name": "Luca",
                    "created_ms": 1_798_640_100_000i64,
                    "tldr": "Both findings checked",
                    "body": null,
                    "reply_to": "t-61tyx.msg-1",
                    "resources": [{"id": "res-review", "reference": "t-61tyx:/design/review.md"}],
                    "to": []
                },
                {
                    "id": "msg-3",
                    "reference": "t-61tyx.msg-3",
                    "seq": 12,
                    "sender": "iam-luca",
                    "sender_name": "Luca",
                    "created_ms": 1_798_640_160_000i64,
                    "tldr": "Ready to ship",
                    "body": null,
                    "resources": [{"id": "res-review", "reference": "t-61tyx:/design/review.md"}],
                    "to": []
                }
            ],
            "through": 12,
            "more": false
        }
    ]);
    app.expanded.insert("/design".into());
    let mut all = batch.as_array().unwrap().clone();
    let tings_change = all.remove(0);
    app.apply_net_event(NetEvent::LiveBatch {
        generation: None,
        ting: None,
        changes: vec![tings_change],
        warnings: vec![],
    });
    app.apply_net_event(NetEvent::LiveBatch {
        generation: None,
        ting: Some("t-61tyx".into()),
        changes: all,
        warnings: vec![],
    });
    app
}

#[test]
fn wide_120x40_renders_both_panes_in_dark_and_light_themes() {
    for palette in [Palette::dark(), Palette::light()] {
        let mut app = seeded_app(true);
        let buf = render(&mut app, &palette, 120, 40);
        crate::tui::theme::assert_rgb_buffer(&buf);
        let text = lines_of(&buf).join("\n");

        // Top bar
        assert!(
            text.contains("release-review"),
            "missing ting slug:\n{text}"
        );
        assert!(
            text.contains("Release review"),
            "missing ting title:\n{text}"
        );
        assert!(
            text.contains("3 online · Simen"),
            "missing presence/identity:\n{text}"
        );

        // Tree pane & workflow rollups
        assert!(text.contains("design"), "missing folder:\n{text}");
        assert!(
            text.contains("✉ 4"),
            "missing folder message count:\n{text}"
        );
        assert!(
            !text.contains("active workflows below"),
            "open folder should not show child workflow rollup:\n{text}"
        );
        assert!(text.contains("review.md"), "missing child file:\n{text}");
        assert!(text.contains("✉ 12"), "missing file message count:\n{text}");
        assert!(
            text.contains("│"),
            "missing vertical divider in wide mode:\n{text}"
        );

        // Chat stream, date separator, reply line, and composer
        assert!(text.contains("Bea"), "missing sender Bea:\n{text}");
        assert!(
            text.contains("Initial draft uploaded"),
            "missing first TLDR:\n{text}"
        );
        assert!(text.contains("Luca"), "missing sender Luca:\n{text}");
        assert!(
            text.contains("↳ Bea: Initial draft uploaded"),
            "missing reply context:\n{text}"
        );
        assert!(
            text.contains("Both findings checked"),
            "missing second TLDR:\n{text}"
        );
        assert!(
            text.contains("Ready to ship"),
            "missing grouped follow-up:\n{text}"
        );
        assert!(
            text.contains("Message release-review"),
            "missing composer placeholder:\n{text}"
        );

        // Explicit truecolor background painted (no Color::Reset)
        let bg = buf[(0, 1)].bg;
        assert!(
            matches!(bg, Color::Rgb(_, _, _)),
            "expected Rgb bg, got {bg:?}"
        );
    }
}

#[test]
fn narrow_80x24_and_50x16_flip_between_tree_and_canvas_in_both_themes() {
    for (w, h) in [(80, 24), (50, 16)] {
        for palette in [Palette::dark(), Palette::light()] {
            let mut app = seeded_app(true);
            let t0 = Instant::now();

            // Initially Focus::Tree -> only tree shown, no divider.
            let buf_tree = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_tree);
            let tree_text = lines_of(&buf_tree).join("\n");
            assert!(
                tree_text.contains("design"),
                "{w}x{h} tree missing design:\n{tree_text}"
            );
            assert!(
                !tree_text.contains("│"),
                "{w}x{h} narrow mode should not show divider"
            );

            // Navigate to /design/review.md and open in canvas -> opens in File view with workflow line.
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0); // /design
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0); // /design/notes.md
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0); // /design/review.md
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t0);
            assert_eq!(app.focus, Focus::Canvas);
            assert_eq!(app.canvas_view, CanvasView::File);

            let buf_file = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_file);
            let file_text = lines_of(&buf_file).join("\n");
            assert!(
                file_text.contains("/design/review.md"),
                "{w}x{h} file canvas missing path:\n{file_text}"
            );
            assert!(
                file_text.contains("in progress"),
                "{w}x{h} file canvas missing workflow state:\n{file_text}"
            );
            assert!(
                file_text.contains("Luca"),
                "{w}x{h} file canvas missing workflow assignee:\n{file_text}"
            );
            // Loading text is hidden during the first second, then appears after 1s.
            assert!(
                !file_text.contains("Loading file"),
                "{w}x{h} file canvas should not flash loading immediately:\n{file_text}"
            );
            app.file_loading_since = Some(t0 - std::time::Duration::from_secs(2));
            let buf_file_delayed = render(&mut app, &palette, w, h);
            let file_text_delayed = lines_of(&buf_file_delayed).join("\n");
            assert!(
                file_text_delayed.contains("Loading file"),
                "{w}x{h} file canvas should show loading after 1s:\n{file_text_delayed}"
            );

            // Switch to Chat view via `Right` -> shows node-specific composer placeholder.
            app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), t0);
            assert_eq!(app.canvas_view, CanvasView::Chat);
            let buf_canvas = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_canvas);
            let canvas_text = lines_of(&buf_canvas).join("\n");
            assert!(
                canvas_text.contains("Message review.md"),
                "{w}x{h} canvas missing node-specific placeholder:\n{canvas_text}"
            );
        }
    }
}

#[test]
fn readonly_mode_and_reconnecting_and_too_small_render_clearly() {
    let palette = Palette::dark();
    let mut app = seeded_app(false);
    app.apply_net_event(NetEvent::LiveDisconnected {
        reason: "connection reset".into(),
    });
    let buf = render(&mut app, &palette, 120, 40);
    let text = lines_of(&buf).join("\n");
    assert!(text.contains("Read-only · set TING_IDENTITY to join"));
    assert!(text.contains("reconnecting"));

    // Below 40x10 shows resize notice cleanly without panicking.
    let small = render(&mut app, &palette, 32, 8);
    crate::tui::theme::assert_rgb_buffer(&small);
    let small_text = lines_of(&small).join("\n");
    assert!(small_text.contains("Terminal too small"));
    assert!(small_text.contains("32×8"));

    // Resizing back up preserves selection and renders cleanly.
    let restored = render(&mut app, &palette, 120, 40);
    assert!(lines_of(&restored).join("\n").contains("release-review"));
}

#[test]
fn scrolled_up_chat_shows_scroll_badge_and_new_indicator() {
    let palette = Palette::dark();
    let mut app = seeded_app(true);
    // Load enough messages to overflow a 16-row viewport.
    let mut items = Vec::new();
    for seq in 1..=30i64 {
        items.push(json!({
            "id": format!("msg-{seq}"),
            "reference": format!("t-61tyx.msg-{seq}"),
            "seq": seq,
            "sender": if seq % 2 == 0 { "iam-bea" } else { "iam-luca" },
            "sender_name": if seq % 2 == 0 { "Bea" } else { "Luca" },
            "created_ms": 1_798_600_000_000i64 + seq * 600_000,
            "tldr": format!("Message number {seq}"),
            "body": null,
            "resources": [],
            "to": []
        }));
    }
    app.apply_net_event(NetEvent::LiveBatch {
        generation: Some(2),
        ting: Some("t-61tyx".into()),
        changes: vec![json!({
            "view": "chat:root:self",
            "snapshot": items,
            "through": 30,
            "more": true
        })],
        warnings: vec![],
    });

    // Initial render at bottom, then scroll up.
    let _ = render(&mut app, &palette, 120, 20);
    let t0 = Instant::now();
    app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), t0);
    let buf_up = render(&mut app, &palette, 120, 20);
    let up_text = lines_of(&buf_up).join("\n");
    assert!(
        up_text.contains("↓"),
        "expected scroll-down indicator:\n{up_text}"
    );
    assert!(!app.chat_scroll.follow_bottom);

    // A new message arrives while scrolled up -> anchor stays put and `↓ new` appears.
    let anchor_before = app.chat_scroll.anchor;
    app.apply_net_event(NetEvent::LiveBatch {
        generation: Some(2),
        ting: Some("t-61tyx".into()),
        changes: vec![json!({
            "view": "chat:root:self",
            "append": [{
                "id": "msg-31",
                "reference": "t-61tyx.msg-31",
                "seq": 31,
                "sender": "iam-bea",
                "sender_name": "Bea",
                "created_ms": 1_798_650_000_000i64,
                "tldr": "Brand new arrival",
                "body": null,
                "resources": [],
                "to": []
            }],
            "through": 31,
            "more": false
        })],
        warnings: vec![],
    });
    let buf_new = render(&mut app, &palette, 120, 20);
    let new_text = lines_of(&buf_new).join("\n");
    assert_eq!(app.chat_scroll.anchor, anchor_before);
    assert!(
        new_text.contains("↓ new"),
        "expected `↓ new` badge:\n{new_text}"
    );

    // End (and Home) jump back to bottom and clear `↓ new`.
    app.on_key(
        KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        t0 + Duration::from_millis(10),
    );
    let buf_bot = render(&mut app, &palette, 120, 20);
    let bot_text = lines_of(&buf_bot).join("\n");
    assert!(app.chat_scroll.follow_bottom);
    assert!(bot_text.contains("Brand new arrival"));
    assert!(!bot_text.contains("↓ new"));
}

#[test]
fn file_view_renders_markdown_numbered_text_and_binary_metadata_in_both_themes() {
    let t0 = Instant::now();
    for palette in [Palette::dark(), Palette::light()] {
        let mut app = seeded_app(true);
        // Open /design/review.md (Markdown)
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t0);
        let view_id = app.canvas_target.file_view_id();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": view_id,
                "snapshot": [{
                    "id": "res-review",
                    "path": "/design/review.md",
                    "kind": "file",
                    "format": "text",
                    "storage": "inline",
                    "content": "# Release notes\n\n- Check **examples**\n- Verify `ting tui`"
                }],
                "more": false
            })],
            warnings: vec![],
        });
        let buf = render(&mut app, &palette, 120, 40);
        crate::tui::theme::assert_rgb_buffer(&buf);
        let text = lines_of(&buf).join("\n");
        assert!(text.contains("Release notes"), "missing heading:\n{text}");
        assert!(
            text.contains("Check examples"),
            "missing list item:\n{text}"
        );

        // Plain non-Markdown text gets line numbers (`1 │`).
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(3),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": view_id,
                "snapshot": [{
                    "id": "res-review",
                    "path": "/design/notes.txt",
                    "kind": "file",
                    "format": "text",
                    "storage": "inline",
                    "content": "alpha\nbeta\ngamma"
                }],
                "more": false
            })],
            warnings: vec![],
        });
        let buf_txt = render(&mut app, &palette, 120, 40);
        crate::tui::theme::assert_rgb_buffer(&buf_txt);
        let txt_text = lines_of(&buf_txt).join("\n");
        assert!(
            txt_text.contains("1 │ alpha"),
            "missing line numbers:\n{txt_text}"
        );
        assert!(
            txt_text.contains("3 │ gamma"),
            "missing line 3:\n{txt_text}"
        );

        // Binary / blob metadata view.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(4),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": view_id,
                "snapshot": [{
                    "id": "res-review",
                    "path": "/design/clip.bin",
                    "kind": "file",
                    "format": "binary",
                    "storage": "blob",
                    "size": 131072,
                    "owner": "iam-luca",
                    "updated_ms": 1_798_640_173_112i64
                }],
                "more": false
            })],
            warnings: vec![],
        });
        let buf_bin = render(&mut app, &palette, 120, 40);
        crate::tui::theme::assert_rgb_buffer(&buf_bin);
        let bin_text = lines_of(&buf_bin).join("\n");
        assert!(
            bin_text.contains("Binary file"),
            "missing binary label:\n{bin_text}"
        );
        assert!(bin_text.contains("128.0 KiB"), "missing size:\n{bin_text}");
        assert!(bin_text.contains("Luca"), "missing owner:\n{bin_text}");
    }
}

#[test]
fn overlays_render_cleanly_at_120x40_80x24_and_50x16_in_both_themes() {
    let t0 = Instant::now();
    for (w, h) in [(120, 40), (80, 24), (50, 16)] {
        for palette in [Palette::dark(), Palette::light()] {
            // Quick open with Names + Search error verbatim.
            let mut app = seeded_app(true);
            app.on_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL), t0);
            app.apply_net_event(NetEvent::NamesPage {
                ting_id: "t-61tyx".into(),
                generation: 1,
                items: vec![
                    json!({"id": "res-spec", "path": "/design/api/spec.md", "kind": "file"}),
                ],
                done: true,
                error: None,
            });
            app.on_key(KeyEvent::new(KeyCode::Char('"'), KeyModifiers::NONE), t0);
            app.tick(t0 + Duration::from_millis(250));
            app.apply_net_event(NetEvent::SearchResult {
                seq: 1,
                result: Err("unterminated phrase".into()),
            });
            let buf_qo = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_qo);
            let qo_text = lines_of(&buf_qo).join("\n");
            assert!(
                qo_text.contains("Quick open"),
                "{w}x{h} missing Quick open:\n{qo_text}"
            );
            assert!(
                qo_text.contains("Names"),
                "{w}x{h} missing Names:\n{qo_text}"
            );
            assert!(
                qo_text.contains("Search"),
                "{w}x{h} missing Search:\n{qo_text}"
            );
            assert!(
                qo_text.contains("unterminated phrase"),
                "{w}x{h} missing verbatim search error:\n{qo_text}"
            );

            // Help overlay.
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), t0);
            app.on_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), t0);
            let buf_help = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_help);
            let help_text = lines_of(&buf_help).join("\n");
            assert!(
                help_text.contains("Keys"),
                "{w}x{h} missing Keys:\n{help_text}"
            );

            // Ting picker overlay.
            app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), t0);
            app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL), t0);
            let buf_tp = render(&mut app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_tp);
            let tp_text = lines_of(&buf_tp).join("\n");
            assert!(
                tp_text.contains("Switch ting"),
                "{w}x{h} missing Switch ting:\n{tp_text}"
            );

            // Registration overlay.
            let mut reg_app = App::new(true, None);
            reg_app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Unregistered));
            assert!(matches!(reg_app.overlay, Some(Overlay::Register(_))));
            let buf_reg = render(&mut reg_app, &palette, w, h);
            crate::tui::theme::assert_rgb_buffer(&buf_reg);
            let reg_text = lines_of(&buf_reg).join("\n");
            assert!(
                reg_text.contains("Register human identity"),
                "{w}x{h} missing registration title:\n{reg_text}"
            );
            assert!(
                reg_text.contains("Name (required)"),
                "{w}x{h} missing Name:\n{reg_text}"
            );
        }
    }
}

#[test]
fn mouse_clicks_select_tree_toggle_folder_and_switch_view_tabs() {
    let palette = Palette::dark();
    let mut app = seeded_app(true);
    let t0 = Instant::now();
    // Render once at 120x40 to populate layout rects.
    let _ = render(&mut app, &palette, 120, 40);

    // Click row 2 (/design/notes.md -> index 2: 0='/', 1='/design', 2='/design/notes.md')
    let tree = app.layout.tree_area;
    let click_notes = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tree.x + 8,
        row: tree.y + 2,
        modifiers: KeyModifiers::NONE,
    };
    assert!(app.on_mouse(click_notes, t0));
    assert_eq!(app.selected_path, "/design/notes.md");
    assert_eq!(app.canvas_target.path, "/design/notes.md");
    assert_eq!(app.canvas_view, CanvasView::File);

    // Re-render to get Chat/File tab positions for /design/notes.md, then click Chat tab.
    let _ = render(&mut app, &palette, 120, 40);
    let chat_tab = app.layout.chat_tab.expect("chat_tab rect");
    let click_chat = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: chat_tab.x + 1,
        row: chat_tab.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(app.on_mouse(click_chat, t0));
    assert_eq!(app.canvas_view, CanvasView::Chat);
    assert_eq!(app.focus, Focus::Canvas);

    // Click folder marker on `/design` (row 1, depth 1 -> marker at tree.x + 3).
    assert!(app.expanded.contains("/design"));
    let click_marker = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: tree.x + 3,
        row: tree.y + 1,
        modifiers: KeyModifiers::NONE,
    };
    assert!(app.on_mouse(click_marker, t0));
    assert!(!app.expanded.contains("/design"));
}

#[test]
fn untrusted_ansi_and_bidi_sequences_are_stripped_before_drawing() {
    let palette = Palette::dark();
    let mut app = seeded_app(true);
    let t0 = Instant::now();
    // Inject malicious ANSI escapes & bidi overrides in a file path, sender, tldr and content.
    app.apply_net_event(NetEvent::LiveBatch {
        generation: Some(2),
        ting: Some("t-61tyx".into()),
        changes: vec![json!({
            "view": "folder:/",
            "upsert": [{
                "id": "res-evil",
                "path": "/\x1b[31mevil\u{202e}txt\x1b]0;title\x07.txt",
                "kind": "file",
                "format": "text",
                "storage": "inline"
            }]
        })],
        warnings: vec![],
    });
    let buf = render(&mut app, &palette, 120, 40);
    let rendered = lines_of(&buf).join("\n");
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains('\u{202e}'));
    assert!(!rendered.contains('\x07'));
    assert!(
        rendered.contains("eviltxt.txt"),
        "sanitized filename missing:\n{rendered}"
    );
    let _ = t0;
}

#[test]
fn overlays_clear_background_text_behind_panel() {
    let t0 = Instant::now();
    let palette = Palette::dark();
    let mut app = seeded_app(true);
    // Open Quick open over the full tree and chat at 80x24 and type a short query
    // that matches nothing so the panel has blank rows over tree/chat content.
    app.on_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL), t0);
    app.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE), t0);
    app.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE), t0);
    let buf = render(&mut app, &palette, 80, 24);
    let rect = app.layout.overlay_area.expect("overlay rect");
    let mut panel_lines = Vec::new();
    for y in rect.y..rect.y + rect.height {
        let mut row = String::new();
        for x in rect.x..rect.x + rect.width {
            row.push_str(buf.cell((x, y)).unwrap().symbol());
        }
        panel_lines.push(row);
    }
    let panel_text = panel_lines.join("\n");
    assert!(
        !panel_text.contains("review.md") && !panel_text.contains("Luca"),
        "background text leaked through Quick open:\n{panel_text}"
    );
    // The bottom padding row inside the panel must be completely blank.
    let last_row = panel_lines.last().unwrap();
    assert!(
        last_row.trim().is_empty(),
        "expected blank bottom padding row in overlay, got: {last_row:?}"
    );
}

#[test]
fn chat_leaves_blank_line_before_composer_and_renders_sender_in_accent() {
    let palette = Palette::dark();
    let mut app = seeded_app(true);
    app.focus = Focus::Canvas;
    let buf = render(&mut app, &palette, 120, 40);
    let lines = lines_of(&buf);

    // Find the composer inset rectangle's top row (`▎` bar at canvas_x + 1, no `▄`/`▀` rows).
    let canvas_x = app.layout.canvas_area.x;
    let canvas_w = app.layout.canvas_area.width;
    let bar_x = canvas_x + 1;
    let composer_top = (0..40u16)
        .find(|&y| buf.cell((bar_x, y)).unwrap().symbol() == "▎")
        .expect("composer left accent bar missing") as usize;
    assert!(composer_top >= 2);
    assert!(
        !lines.iter().any(|l| l.contains('▄') || l.contains('▀')),
        "composer should be a clean inset rectangle without ▄/▀ half-block rows"
    );
    // Full-height left accent bar on all 3 rows of the single-line composer (top pad, body, bottom pad).
    use crate::tui::theme::col;
    for dy in 0..3u16 {
        let cell = buf.cell((bar_x, composer_top as u16 + dy)).unwrap();
        assert_eq!(cell.symbol(), "▎");
        assert_eq!(cell.fg, col(palette.accent));
        assert_eq!(cell.bg, col(palette.panel));
    }
    // Left/right 1-column inset margin stays on plain canvas background.
    assert_eq!(
        buf.cell((canvas_x, composer_top as u16)).unwrap().bg,
        col(palette.canvas)
    );
    assert_eq!(
        buf.cell((canvas_x + canvas_w - 1, composer_top as u16))
            .unwrap()
            .bg,
        col(palette.canvas)
    );
    // The row immediately above the composer in the canvas area must be blank.
    let row_above: String = (canvas_x..canvas_x + canvas_w)
        .map(|x| buf.cell((x, (composer_top - 1) as u16)).unwrap().symbol())
        .collect();
    assert!(
        row_above.trim().is_empty(),
        "expected blank row between last message and composer, got: {row_above:?}"
    );

    // Bottom hint line sits on plain canvas background with an empty row above it.
    let hint_y = 39u16;
    assert_eq!(
        buf.cell((1, hint_y)).unwrap().bg,
        palette.canvas.into(),
        "bottom hint line should sit on plain canvas background"
    );
    let blank_above_hint: String = (0..120)
        .map(|x| buf.cell((x, hint_y - 1)).unwrap().symbol())
        .collect();
    assert!(
        blank_above_hint.trim().is_empty(),
        "expected empty row above bottom hint line, got: {blank_above_hint:?}"
    );

    // Sender name ("Luca") in chat renders in palette.accent.
    let mut found_accent_sender = false;
    for y in 1..composer_top as u16 {
        let row_str: String = (canvas_x..canvas_x + canvas_w)
            .map(|x| buf.cell((x, y)).unwrap().symbol())
            .collect();
        if let Some(pos) = row_str.find("Luca") {
            let fg = buf.cell((canvas_x + pos as u16, y)).unwrap().fg;
            if fg == palette.accent.into() {
                found_accent_sender = true;
                break;
            }
        }
    }
    assert!(
        found_accent_sender,
        "expected sender name Luca in chat to render in palette.accent"
    );
}

#[test]
fn two_pane_mutes_tree_when_canvas_has_focus_and_restores_when_tree_focused() {
    let palette = Palette::dark();
    let mut app = seeded_app(true);

    // Tree focused: selected row (`/`) uses palette.peak and active workflow rollup uses palette.warn.
    app.focus = Focus::Tree;
    let buf_tree = render(&mut app, &palette, 120, 40);
    let tree_x = app.layout.tree_area.x;
    let tree_y = app.layout.tree_area.y;
    let sel_fg_active = buf_tree.cell((tree_x + 3, tree_y)).unwrap().fg;
    assert_eq!(
        sel_fg_active,
        palette.peak.into(),
        "active tree selection should use palette.peak"
    );

    // Canvas focused: tree mutes (selected row uses palette.soft, unselected rows use palette.dim).
    app.focus = Focus::Canvas;
    let buf_canvas = render(&mut app, &palette, 120, 40);
    let sel_fg_muted = buf_canvas.cell((tree_x + 3, tree_y)).unwrap().fg;
    let unsel_fg_muted = buf_canvas.cell((tree_x + 5, tree_y + 1)).unwrap().fg;
    assert_eq!(
        sel_fg_muted,
        palette.soft.into(),
        "muted tree selection should still be findable in palette.soft"
    );
    assert_eq!(
        unsel_fg_muted,
        palette.dim.into(),
        "unselected tree rows should mute to palette.dim when canvas has focus"
    );
}

#[test]
fn literal_file_view_preserves_yaml_python_and_tab_indentation() {
    use crate::tui::app::CanvasView;
    use crate::tui::model::{ResourceKind, ResourceRow};

    let mut app = seeded_app(true);
    let palette = Palette::dark();

    // 1. Indented YAML
    app.canvas_target.path = "/release/rollout.yaml".into();
    app.canvas_target.kind = ResourceKind::File;
    app.canvas_view = CanvasView::File;
    app.model.file.loaded = true;
    app.model.file.error = None;
    app.model.file.resource = Some(
        ResourceRow::parse(&json!({
            "id": "res-yaml",
            "path": "/release/rollout.yaml",
            "kind": "file",
            "format": "text",
            "storage": "inline",
            "mime": "text/yaml",
            "bytes": 64,
            "content": "stages:\n  - name: canary\n    weight: 10\n      nested: true\n"
        }))
        .unwrap(),
    );
    let yaml_buf = render(&mut app, &palette, 120, 40);
    let yaml_text = lines_of(&yaml_buf).join("\n");
    assert!(
        yaml_text.contains(" 1 │ stages:"),
        "missing line 1:\n{yaml_text}"
    );
    assert!(
        yaml_text.contains(" 2 │   - name: canary"),
        "missing 2-space YAML indent:\n{yaml_text}"
    );
    assert!(
        yaml_text.contains(" 3 │     weight: 10"),
        "missing 4-space YAML indent:\n{yaml_text}"
    );
    assert!(
        yaml_text.contains(" 4 │       nested: true"),
        "missing 6-space YAML indent:\n{yaml_text}"
    );

    // 2. Indented Python + tabs aligned to 4-column stops
    app.model.file.resource = Some(
        ResourceRow::parse(&json!({
            "id": "res-py",
            "path": "/script.py",
            "kind": "file",
            "format": "text",
            "storage": "inline",
            "mime": "text/x-python",
            "bytes": 64,
            "content": "def f(x):\n    if x:\n\t\treturn x  # ok\na\tb\n"
        }))
        .unwrap(),
    );
    let py_buf = render(&mut app, &palette, 120, 40);
    let py_text = lines_of(&py_buf).join("\n");
    assert!(
        py_text.contains(" 2 │     if x:"),
        "missing 4-space Python indent:\n{py_text}"
    );
    assert!(
        py_text.contains(" 3 │         return x  # ok"),
        "missing 2-tab (8-space) indent + inner spaces:\n{py_text}"
    );
    assert!(
        py_text.contains(" 4 │ a   b"),
        "tab after 'a' should align to 4-column stop (3 spaces):\n{py_text}"
    );
}

#[test]
fn reset_snapshot_preserves_anchor_across_draws_until_older_pages_restore_it() {
    let mut app = seeded_app(true);
    let palette = Palette::dark();
    let msg = |seq: i64| {
        json!({
            "id": format!("msg-{seq}"),
            "reference": format!("t-61tyx.msg-{seq}"),
            "seq": seq,
            "sender": "iam-bea",
            "sender_name": "Bea",
            "created_ms": 1_798_600_000_000i64 + seq * 1_000,
            "tldr": format!("Message {seq}"),
            "body": null,
            "resources": [],
            "to": []
        })
    };

    // Start with 101..=260 loaded and scrolled back to message 150.
    let initial: Vec<_> = (101..=260).map(msg).collect();
    app.apply_net_event(NetEvent::LiveBatch {
        generation: Some(2),
        ting: Some("t-61tyx".into()),
        changes: vec![json!({
            "view": "chat:root:self",
            "snapshot": initial,
            "through": 260,
            "more": true,
            "membership_rev": 1
        })],
        warnings: vec![],
    });
    app.chat_scroll.follow_bottom = false;
    app.chat_scroll.anchor = Some((150, 0));
    let _ = render(&mut app, &palette, 120, 20);
    assert_eq!(app.chat_scroll.anchor, Some((150, 0)));
    app.drain_outbound();

    // Server sends `reset: true` with only the newest page (211..=261).
    let reset_rows: Vec<_> = (211..=261).map(msg).collect();
    app.apply_net_event(NetEvent::LiveBatch {
        generation: Some(2),
        ting: Some("t-61tyx".into()),
        changes: vec![json!({
            "view": "chat:root:self",
            "snapshot": reset_rows,
            "through": 261,
            "more": true,
            "reset": true,
            "membership_rev": 2
        })],
        warnings: vec![],
    });
    assert!(app.drain_outbound().iter().any(|c| matches!(
        c,
        crate::tui::net::NetCommand::LoadOlderMessages { before: 211, .. }
    )));

    // Drawing before older pages arrive must NOT overwrite anchor (150, 0).
    let _ = render(&mut app, &palette, 120, 20);
    assert!(!app.chat_scroll.follow_bottom);
    assert_eq!(app.chat_scroll.anchor, Some((150, 0)));

    // First older page (161..=210) arrives: still above 150, so another page is requested
    // and drawing still preserves anchor (150, 0).
    let page1: Vec<_> = (161..=210).map(msg).collect();
    app.apply_net_event(NetEvent::OlderMessages {
        ting_id: "t-61tyx".into(),
        view_id: "chat:root:self".into(),
        before: 211,
        result: Ok((page1, true)),
    });
    assert!(app.drain_outbound().iter().any(|c| matches!(
        c,
        crate::tui::net::NetCommand::LoadOlderMessages { before: 161, .. }
    )));
    let _ = render(&mut app, &palette, 120, 20);
    assert!(!app.chat_scroll.follow_bottom);
    assert_eq!(app.chat_scroll.anchor, Some((150, 0)));

    // Second older page (111..=160) arrives: message 150 is back in the loaded window
    // and renders at the top of the viewport.
    let page2: Vec<_> = (111..=160).map(msg).collect();
    app.apply_net_event(NetEvent::OlderMessages {
        ting_id: "t-61tyx".into(),
        view_id: "chat:root:self".into(),
        before: 161,
        result: Ok((page2, true)),
    });
    let buf = render(&mut app, &palette, 120, 20);
    assert!(!app.chat_scroll.follow_bottom);
    assert_eq!(app.chat_scroll.anchor, Some((150, 0)));
    let rendered = lines_of(&buf).join("\n");
    assert!(
        rendered.contains("Message 150"),
        "expected Message 150 at top after restore:\n{rendered}"
    );
}
