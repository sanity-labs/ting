//! Startup-only terminal background theme probe, ported from Spinor's TUI.
//! Completes before any UI event reader starts and flushes pending input.
use std::io;
use std::time::Duration;

pub(super) fn query() -> io::Result<bool> {
    let _flush = FlushInput;
    let mut options = terminal_colorsaurus::QueryOptions::default();
    options.timeout = Duration::from_secs(1);
    terminal_colorsaurus::theme_mode(options)
        .map(|mode| mode == terminal_colorsaurus::ThemeMode::Light)
        .map_err(io::Error::other)
}

struct FlushInput;
impl Drop for FlushInput {
    fn drop(&mut self) {
        discard_input();
    }
}

#[cfg(unix)]
fn discard_input() {
    // SAFETY: tcflush only discards queued input on the stdin tty.
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
}

#[cfg(windows)]
fn discard_input() {
    use windows_sys::Win32::System::Console::{
        FlushConsoleInputBuffer, GetStdHandle, STD_INPUT_HANDLE,
    };
    // SAFETY: flush the process's console input queue before UI startup.
    unsafe { FlushConsoleInputBuffer(GetStdHandle(STD_INPUT_HANDLE)) };
}

#[cfg(not(any(unix, windows)))]
fn discard_input() {
    use ratatui::crossterm::event;
    for _ in 0..1024 {
        if !event::poll(Duration::ZERO).unwrap_or(false) || event::read().is_err() {
            break;
        }
    }
}
