//! Terminal interface (`ting tui`). Owns terminal setup, panic-safe restore,
//! startup theme detection and the non-blocking event loop.

pub mod app;
pub mod composer;
pub mod markdown;
pub mod model;
pub mod net;
pub mod overlays;
#[cfg(test)]
pub mod testing;
pub mod text;
pub mod theme;
mod theme_probe;
pub mod ui;

use std::io::{self, IsTerminal, Stdout};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::http::Client;
use crate::tui::app::App;
use crate::tui::net::NetHandle;
use crate::tui::theme::Palette;

const NETWORK_REDRAW_INTERVAL: Duration = Duration::from_millis(160);
const POLL_SLICE: Duration = Duration::from_millis(40);

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);
static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);
static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();

pub fn run(client: Client, requested_ting: Option<String>) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("ting tui requires an interactive terminal");
    }

    let _ = UI_THREAD.set(std::thread::current().id());
    SIGNAL_STOP.store(false, Ordering::SeqCst);
    install_signal_handler();
    spawn_tty_hangup_watcher();

    // Probe light/dark terminal background BEFORE raw mode or any event reader.
    let palette = theme::detect_terminal();
    let has_identity = client.has_identity();

    let (mut net, net_rx) = NetHandle::spawn(client);
    let mut app = App::new(has_identity, requested_ting);
    for cmd in app.drain_outbound() {
        net.send(cmd);
    }

    let mut term = TerminalGuard::enter()?;
    let run_result = event_loop(&mut term.terminal, &mut app, &mut net, &net_rx, &palette);
    drop(term);
    net.shutdown();
    run_result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    net: &mut NetHandle,
    net_rx: &std::sync::mpsc::Receiver<net::NetEvent>,
    palette: &Palette,
) -> Result<()> {
    let mut dirty = true;
    let mut immediate = true;
    let mut last_draw = Instant::now()
        .checked_sub(NETWORK_REDRAW_INTERVAL)
        .unwrap_or_else(Instant::now);

    loop {
        if dirty && (immediate || last_draw.elapsed() >= NETWORK_REDRAW_INTERVAL) {
            terminal.draw(|frame| {
                let area = frame.area();
                ui::draw(frame, area, app, palette);
            })?;
            dirty = false;
            immediate = false;
            last_draw = Instant::now();
            // Render pass may set `chat_scroll.near_top` -> trigger older paging right away.
            if app.maybe_request_older_messages() {
                for cmd in app.drain_outbound() {
                    net.send(cmd);
                }
            }
        }

        if app.quit || SIGNAL_STOP.load(Ordering::Relaxed) {
            return Ok(());
        }

        let now = Instant::now();
        let mut wait = POLL_SLICE;
        if dirty {
            let until_draw = NETWORK_REDRAW_INTERVAL.saturating_sub(last_draw.elapsed());
            wait = wait.min(until_draw);
        }
        if let Some(deadline) = app.next_timer_deadline() {
            wait = wait.min(deadline.saturating_duration_since(now));
        }

        if event::poll(wait)? {
            // Drain all ready terminal events before drawing.
            loop {
                let ev = event::read()?;
                let ev_now = Instant::now();
                match ev {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        app.on_key(key, ev_now);
                        dirty = true;
                        immediate = true;
                    }
                    Event::Paste(text) => {
                        app.on_paste(&text, ev_now);
                        dirty = true;
                        immediate = true;
                    }
                    Event::Mouse(mouse) => {
                        if app.on_mouse(mouse, ev_now) {
                            dirty = true;
                            immediate = true;
                        }
                    }
                    Event::Resize(w, h) => {
                        app.on_resize(w, h);
                        dirty = true;
                        immediate = true;
                    }
                    _ => {}
                }
                if app.quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }

        // Drain all queued network events without blocking.
        while let Ok(ev) = net_rx.try_recv() {
            app.apply_net_event(ev);
            dirty = true;
        }

        if app.tick(Instant::now()) {
            dirty = true;
            immediate = true;
        }

        for cmd in app.drain_outbound() {
            net.send(cmd);
        }
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(e.into());
        }
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        if ratatui::crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
            && execute!(
                stdout,
                ratatui::crossterm::event::PushKeyboardEnhancementFlags(
                    ratatui::crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                )
            )
            .is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                restore_terminal();
                return Err(e.into());
            }
        };
        let _ = terminal.clear();
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        restore_terminal();
    }
}

fn restore_terminal() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(
            stdout,
            ratatui::crossterm::event::PopKeyboardEnhancementFlags
        );
    }
    let _ = execute!(
        stdout,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
}

#[cfg(unix)]
fn spawn_tty_hangup_watcher() {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLHUP: i16 = 0x0010;
    const POLLNVAL: i16 = 0x0020;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }

    let _ = std::thread::Builder::new()
        .name("ting-tui-tty-watch".into())
        .spawn(|| {
            // Poll stdin with POLLIN (never reading from it): on macOS and Linux, poll(2)
            // reports POLLHUP/POLLERR/POLLNVAL as soon as the controlling terminal closes.
            let mut pfd = PollFd {
                fd: 0,
                events: POLLIN,
                revents: 0,
            };
            loop {
                std::thread::sleep(Duration::from_millis(200));
                if !TERMINAL_ACTIVE.load(Ordering::SeqCst) {
                    continue;
                }
                pfd.revents = 0;
                let n = unsafe { poll(&mut pfd, 1, 0) };
                if n > 0 && (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) != 0 {
                    SIGNAL_STOP.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(500));
                    restore_terminal();
                    std::process::exit(1);
                }
            }
        });
}

#[cfg(not(unix))]
fn spawn_tty_hangup_watcher() {}

fn install_signal_handler() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static WATCHDOG: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = ctrlc::set_handler(|| {
        SIGNAL_STOP.store(true, Ordering::SeqCst);
        if !WATCHDOG.swap(true, Ordering::SeqCst) {
            let _ = std::thread::Builder::new()
                .name("ting-tui-exit".into())
                .spawn(|| {
                    std::thread::sleep(Duration::from_millis(600));
                    restore_terminal();
                    std::process::exit(1);
                });
        }
    });
}

fn install_panic_hook() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let on_ui_thread = UI_THREAD
            .get()
            .is_none_or(|&id| id == std::thread::current().id());
        if on_ui_thread {
            restore_terminal();
        }
        prev(info);
    }));
}
