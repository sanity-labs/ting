//! Fixed, explicit truecolor palettes ported from Spinor's TUI. No rendering
//! depends on the terminal's mutable ANSI palette or default foreground/background.
use ratatui::style::{Color, Modifier, Style};

pub type Rgb = (u8, u8, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Palette {
    pub canvas: Rgb,
    pub text: Rgb,
    pub soft: Rgb,
    pub muted: Rgb,
    pub dim: Rgb,
    pub panel: Rgb,
    pub panel_hi: Rgb,
    pub user_bg: Rgb,
    pub peak: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub err: Rgb,
    pub code: Rgb,
    pub code_bg: Rgb,
    pub link: Rgb,
    pub status: Rgb,
    pub selection_text: Rgb,
    pub selection_muted: Rgb,
    pub accent: Rgb,
    pub self_sender: Rgb,
    pub head: Rgb,
}

impl Palette {
    pub const fn dark() -> Self {
        Self {
            canvas: (22, 22, 28),
            text: (232, 232, 238),
            soft: (210, 210, 220),
            muted: (166, 166, 180),
            dim: (145, 145, 160),
            panel: (44, 44, 54),
            panel_hi: (68, 68, 82),
            user_bg: (56, 56, 68),
            peak: (236, 234, 255),
            ok: (128, 204, 156),
            warn: (238, 186, 98),
            err: (238, 112, 112),
            code: (196, 182, 255),
            code_bg: (80, 80, 96),
            link: (138, 176, 240),
            status: (172, 168, 218),
            selection_text: (22, 22, 28),
            selection_muted: (70, 70, 84),
            accent: (164, 142, 250),
            self_sender: (244, 146, 78),
            head: (255, 255, 255),
        }
    }

    pub const fn light() -> Self {
        Self {
            canvas: (250, 250, 252),
            text: (32, 34, 44),
            soft: (52, 54, 68),
            muted: (78, 80, 95),
            dim: (110, 112, 126),
            panel: (224, 224, 232),
            panel_hi: (192, 192, 208),
            user_bg: (208, 208, 220),
            peak: (50, 36, 100),
            ok: (29, 107, 61),
            warn: (132, 82, 13),
            err: (170, 42, 49),
            code: (97, 56, 156),
            code_bg: (176, 176, 194),
            link: (33, 82, 164),
            status: (96, 71, 146),
            selection_text: (250, 250, 252),
            selection_muted: (226, 226, 238),
            accent: (92, 62, 184),
            self_sender: (192, 82, 16),
            head: (32, 24, 61),
        }
    }

    #[allow(dead_code)]
    pub fn base(self) -> Style {
        fg(self.text).bg(col(self.canvas))
    }

    /// Detect the process's light/dark theme once. Errors or timeouts use the
    /// deterministic `COLORFGBG` hint / dark fallback.
    pub fn detect<E>(query: impl FnOnce() -> Result<bool, E>, hint: Option<&str>) -> Self {
        let light = query().unwrap_or_else(|_| colorfgbg_light(hint));
        if light { Self::light() } else { Self::dark() }
    }
}

fn colorfgbg_light(hint: Option<&str>) -> bool {
    // COLORFGBG contains palette indices, not RGB. Only infer conventional
    // light backgrounds; malformed/unknown/dark hints use our dark fallback.
    matches!(
        hint.and_then(|s| s.rsplit(';').next()?.parse::<u8>().ok()),
        Some(7 | 15)
    )
}

#[allow(dead_code)]
pub fn mix(a: Rgb, b: Rgb, k: f32) -> Rgb {
    let k = k.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

pub fn col(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

pub fn fg(c: Rgb) -> Style {
    Style::new().fg(col(c)).underline_color(col(c))
}

pub fn bold(c: Rgb) -> Style {
    fg(c).add_modifier(Modifier::BOLD)
}

pub fn on(f: Rgb, b: Rgb) -> Style {
    fg(f).bg(col(b))
}

pub fn bg_fill(b: Rgb) -> Style {
    Style::new().bg(col(b)).fg(col(b)).underline_color(col(b))
}

pub fn bold_on(f: Rgb, b: Rgb) -> Style {
    bold(f).bg(col(b))
}

pub fn detect_terminal() -> Palette {
    let hint = std::env::var("COLORFGBG").ok();
    Palette::detect(crate::tui::theme_probe::query, hint.as_deref())
}

#[cfg(test)]
pub(crate) fn assert_rgb_buffer(buf: &ratatui::buffer::Buffer) {
    // Include blank canvas cells and underline colors: nothing rendered may
    // inherit a terminal color that could change halfway through a session.
    for cell in &buf.content {
        for color in [cell.fg, cell.bg, cell.underline_color] {
            assert!(
                matches!(color, Color::Rgb(..)),
                "non-RGB {color:?} in {cell:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let luminance = |rgb: Rgb| {
            let linear = |c: u8| {
                let c = f64::from(c) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn auto_uses_detection_then_hint_then_dark_on_timeout_or_failure() {
        for (hint, expected) in [
            (Some("0;15"), Palette::light()),
            (Some("0;7"), Palette::light()),
            (Some("15;0"), Palette::dark()),
            (Some("bad"), Palette::dark()),
            (None, Palette::dark()),
        ] {
            for failure in [
                std::io::ErrorKind::TimedOut,
                std::io::ErrorKind::Unsupported,
            ] {
                assert_eq!(Palette::detect(|| Err::<bool, _>(failure), hint), expected);
            }
        }
        for (light, expected) in [(false, Palette::dark()), (true, Palette::light())] {
            assert_eq!(
                Palette::detect(|| Ok::<_, ()>(light), Some("15;0")),
                expected
            );
        }
    }

    #[test]
    fn important_text_surface_pairs_have_accessible_contrast() {
        for p in [Palette::dark(), Palette::light()] {
            for surface in [p.canvas, p.panel, p.panel_hi, p.user_bg, p.code_bg] {
                for text in [p.text, p.soft] {
                    assert!(contrast(text, surface) >= 4.5, "{text:?} on {surface:?}");
                }
                assert!(contrast(p.muted, surface) >= 3.0, "muted on {surface:?}");
            }
            assert!(contrast(p.selection_text, p.soft) >= 4.5);
            assert!(contrast(p.selection_muted, p.soft) >= 3.0);
            for accent in [p.code, p.link, p.ok, p.warn, p.err] {
                assert!(contrast(accent, p.panel) >= 3.0, "{accent:?} on panel");
            }
            assert!(contrast(p.accent, p.canvas) >= 4.5);
            assert!(contrast(p.accent, p.panel) >= 4.5);
        }
    }

    #[test]
    fn markdown_cache_includes_the_whole_palette_not_just_base_text() {
        let dark = Palette::dark();
        let light = Palette::light();
        let a = crate::tui::markdown::render(
            "`code` [link](https://example.com)",
            80,
            dark.text,
            &dark,
        );
        let b = crate::tui::markdown::render(
            "`code` [link](https://example.com)",
            80,
            dark.text,
            &light,
        );
        assert!(!std::rc::Rc::ptr_eq(&a, &b));
        assert_ne!(a, b);
    }
}
