use std::env;
use std::fmt::Display;
use std::time::Duration;

use crate::models::SystemType;

const RESET: &str = "\x1b[0m";

pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Enabled,
    Disabled,
}

impl ColorMode {
    pub fn detect(is_tty: bool) -> Self {
        let term = env::var("TERM").ok();
        let no_color = env::var("NO_COLOR").ok();
        let clicolor_force = env::var("CLICOLOR_FORCE").ok();
        let force_color = env::var("FORCE_COLOR").ok();
        let clicolor = env::var("CLICOLOR").ok();

        resolve_color_mode(
            is_tty,
            term.as_deref(),
            no_color.as_deref(),
            clicolor_force.as_deref(),
            force_color.as_deref(),
            clicolor.as_deref(),
        )
    }
}

pub fn resolve_color_mode(
    is_tty: bool,
    term: Option<&str>,
    no_color: Option<&str>,
    clicolor_force: Option<&str>,
    force_color: Option<&str>,
    clicolor: Option<&str>,
) -> ColorMode {
    if no_color.is_some_and(|value| !value.is_empty()) {
        return ColorMode::Disabled;
    }

    if is_truthy_force(clicolor_force) || is_truthy_force(force_color) {
        return ColorMode::Enabled;
    }

    if clicolor == Some("0") || term == Some("dumb") {
        return ColorMode::Disabled;
    }

    if is_tty {
        ColorMode::Enabled
    } else {
        ColorMode::Disabled
    }
}

fn is_truthy_force(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.is_empty() && text != "0")
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    color_mode: ColorMode,
}

impl Theme {
    pub fn new(color_mode: ColorMode) -> Self {
        Self { color_mode }
    }

    fn paint(self, ansi_code: &str, text: impl Display) -> String {
        match self.color_mode {
            ColorMode::Enabled => format!("\x1b[{ansi_code}m{text}{RESET}"),
            ColorMode::Disabled => text.to_string(),
        }
    }

    pub fn brand(self, text: impl Display) -> String {
        self.paint("1;96", text)
    }

    pub fn phase(self, text: impl Display) -> String {
        self.paint("1;36", text)
    }

    pub fn spinner(self, text: impl Display) -> String {
        self.paint("96", text)
    }

    pub fn accent(self, text: impl Display) -> String {
        self.paint("36", text)
    }

    pub fn bold(self, text: impl Display) -> String {
        self.paint("1", text)
    }

    pub fn dim(self, text: impl Display) -> String {
        self.paint("2", text)
    }

    pub fn success(self, text: impl Display) -> String {
        self.paint("1;32", text)
    }

    pub fn failure(self, text: impl Display) -> String {
        self.paint("1;31", text)
    }

    pub fn error_detail(self, text: impl Display) -> String {
        self.paint("31", text)
    }

    pub fn warning(self, text: impl Display) -> String {
        self.paint("1;33", text)
    }

    pub fn system_badge(self, system: SystemType, width: usize) -> String {
        let label = system.to_string();
        let padded = format!("{label:<width$}");
        match system {
            SystemType::Nixos => self.paint("34", padded),
            SystemType::Darwin => self.paint("35", padded),
            SystemType::SystemManager => self.paint("36", padded),
        }
    }

    /// Render a crisp thin progress bar (`━━━╺────`) of exact visible width `width`.
    pub fn progress_bar(self, completed: u64, total: u64, width: usize) -> String {
        if width == 0 {
            return String::new();
        }

        if total == 0 {
            return self.dim("─".repeat(width));
        }

        let clamped = completed.min(total);
        if clamped >= total {
            return self.paint("32", "━".repeat(width));
        }

        let filled_units = (u128::from(clamped) * (width as u128)) / u128::from(total);
        let filled = usize::try_from(filled_units).unwrap_or(width).min(width);
        let remaining = width - filled;

        let mut bar = String::new();
        if filled > 0 {
            bar.push_str(&self.paint("36", "━".repeat(filled)));
        }
        if remaining > 0 {
            if filled > 0 || clamped > 0 {
                bar.push_str(&self.paint("96", "╺"));
                if remaining > 1 {
                    bar.push_str(&self.dim("─".repeat(remaining - 1)));
                }
            } else {
                bar.push_str(&self.dim("─".repeat(remaining)));
            }
        }
        bar
    }
}

/// Format a duration concisely for aligned telemetry columns.
pub fn format_duration(duration: Duration) -> String {
    let tenths = (duration.as_millis() + 50) / 100;
    if tenths >= 36_000 {
        let total_secs = tenths / 10;
        let hours = total_secs / 3600;
        let minutes = (total_secs % 3600) / 60;
        return format!("{hours}h {minutes:02}m");
    }

    if tenths >= 600 {
        let total_secs = tenths / 10;
        let minutes = total_secs / 60;
        let seconds = total_secs % 60;
        return format!("{minutes}m {seconds:02}s");
    }

    let whole = tenths / 10;
    let frac = tenths % 10;
    format!("{whole}.{frac}s")
}

/// Strip ANSI CSI/OSC escape sequences and control characters from external text
/// so subprocess output or untrusted names cannot corrupt live terminal layout.
pub fn sanitize_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut output = String::with_capacity(text.len());

    while index < bytes.len() {
        if let Some(escape_len) = ansi_escape_len(&bytes[index..]) {
            index += escape_len;
            continue;
        }

        let ch = text[index..].chars().next().expect("valid utf-8 boundary");
        index += ch.len_utf8();
        if ch == '\t' {
            output.push(' ');
        } else if !ch.is_control() {
            output.push(ch);
        }
    }

    output
}

/// Measure visible display columns of a string, ignoring ANSI escape sequences.
pub fn visible_width(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut width = 0;

    while index < bytes.len() {
        if let Some(escape_len) = ansi_escape_len(&bytes[index..]) {
            index += escape_len;
            continue;
        }

        let ch = text[index..].chars().next().expect("valid utf-8 boundary");
        width += char_display_width(ch);
        index += ch.len_utf8();
    }

    width
}

/// Truncate an ANSI-styled string to at most `max_width` visible columns, appending
/// `…` when clipped and closing any active ANSI styling.
pub fn truncate_ansi(text: &str, max_width: usize) -> String {
    if visible_width(text) <= max_width {
        return text.to_owned();
    }

    if max_width == 0 {
        return String::new();
    }

    let limit = max_width.saturating_sub(1);
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut width = 0;
    let mut output = String::with_capacity(text.len());
    let mut saw_ansi = false;

    while index < bytes.len() {
        if let Some(escape_len) = ansi_escape_len(&bytes[index..]) {
            output.push_str(&text[index..index + escape_len]);
            saw_ansi = true;
            index += escape_len;
            continue;
        }

        let ch = text[index..].chars().next().expect("valid utf-8 boundary");
        let ch_width = char_display_width(ch);
        if width + ch_width > limit {
            break;
        }

        output.push(ch);
        width += ch_width;
        index += ch.len_utf8();
    }

    if saw_ansi {
        output.push_str(RESET);
    }
    output.push('…');
    output
}

/// Return the byte length of a leading ANSI CSI (`ESC [ ...`) or OSC (`ESC ] ... BEL/ST`)
/// sequence, if present.
pub(super) fn ansi_escape_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || bytes[0] != 0x1b {
        return None;
    }

    match bytes[1] {
        b'[' => {
            for (offset, &byte) in bytes[2..].iter().enumerate() {
                if (0x40..=0x7e).contains(&byte) {
                    return Some(offset + 3);
                }
            }
            Some(bytes.len())
        }
        b']' => {
            let mut offset = 2;
            while offset < bytes.len() {
                if bytes[offset] == 0x07 {
                    return Some(offset + 1);
                }
                if bytes[offset] == 0x1b && offset + 1 < bytes.len() && bytes[offset + 1] == b'\\' {
                    return Some(offset + 2);
                }
                offset += 1;
            }
            Some(bytes.len())
        }
        _ => None,
    }
}

fn char_display_width(ch: char) -> usize {
    if ch.is_control() || is_combining_mark(ch) {
        return 0;
    }

    if is_wide_char(ch) {
        2
    } else {
        1
    }
}

fn is_combining_mark(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

fn is_wide_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_mode_respects_no_color_and_force_precedence() {
        assert_eq!(
            resolve_color_mode(
                true,
                Some("xterm-256color"),
                Some("1"),
                Some("1"),
                None,
                None
            ),
            ColorMode::Disabled
        );
        assert_eq!(
            resolve_color_mode(false, None, None, Some("1"), None, None),
            ColorMode::Enabled
        );
        assert_eq!(
            resolve_color_mode(false, None, None, None, Some("true"), None),
            ColorMode::Enabled
        );
        assert_eq!(
            resolve_color_mode(true, Some("dumb"), None, None, None, None),
            ColorMode::Disabled
        );
        assert_eq!(
            resolve_color_mode(true, Some("xterm-256color"), None, None, None, Some("0")),
            ColorMode::Disabled
        );
        assert_eq!(
            resolve_color_mode(true, Some("xterm-256color"), None, None, None, None),
            ColorMode::Enabled
        );
        assert_eq!(
            resolve_color_mode(false, Some("xterm-256color"), None, None, None, None),
            ColorMode::Disabled
        );
    }

    #[test]
    fn format_duration_scales_from_seconds_to_hours() {
        assert_eq!(format_duration(Duration::from_millis(440)), "0.4s");
        assert_eq!(format_duration(Duration::from_millis(450)), "0.5s");
        assert_eq!(format_duration(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(format_duration(Duration::from_millis(59_960)), "1m 00s");
        assert_eq!(format_duration(Duration::from_secs(74)), "1m 14s");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1h 02m");
    }

    #[test]
    fn truncate_ansi_preserves_width_and_resets_color() {
        let theme = Theme::new(ColorMode::Enabled);
        let styled = format!(
            "{} {}",
            theme.brand("evergrande"),
            theme.dim("root@evergrande")
        );

        assert_eq!(visible_width(&styled), "evergrande root@evergrande".len());

        let clipped = truncate_ansi(&styled, 14);
        assert_eq!(visible_width(&clipped), 14);
        assert!(clipped.ends_with("\x1b[0m…"));
    }

    #[test]
    fn sanitize_text_strips_csi_osc_and_control_characters() {
        assert_eq!(
            sanitize_text("\x1b[31merr\x1b[0m\t\x1b]0;title\x07ok\x1b]8;;url\x1b\\!\r\n"),
            "err ok!"
        );
    }

    #[test]
    fn progress_bar_always_matches_requested_width() {
        let theme = Theme::new(ColorMode::Enabled);
        for total in [0, 1, 7, 142] {
            for completed in [0, 1, 3, 7, 142, 200] {
                let bar = theme.progress_bar(completed, total, 12);
                assert_eq!(visible_width(&bar), 12);
            }
        }
    }

    #[test]
    fn system_badge_pads_to_column_width() {
        let theme = Theme::new(ColorMode::Enabled);
        assert_eq!(
            visible_width(&theme.system_badge(SystemType::Nixos, 14)),
            14
        );
        assert_eq!(
            visible_width(&theme.system_badge(SystemType::Darwin, 14)),
            14
        );
        assert_eq!(
            visible_width(&theme.system_badge(SystemType::SystemManager, 14)),
            14
        );
    }
}
