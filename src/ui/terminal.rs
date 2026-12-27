use std::env;
use std::fmt::Write as _;
use std::io::Write;

use super::style::truncate_ansi;

const SYNC_START: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";
const MIN_FOOTER_COLS: usize = 20;
const MIN_FOOTER_ROWS: usize = 2;
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: usize,
    pub rows: usize,
}

impl TerminalSize {
    pub fn detect() -> Self {
        if let Some(size) = query_ioctl_size() {
            return size;
        }

        let cols = env_dimension("COLUMNS").unwrap_or(DEFAULT_COLS);
        let rows = env_dimension("LINES").unwrap_or(DEFAULT_ROWS);
        Self { cols, rows }
    }

    pub fn supports_footer(self) -> bool {
        self.cols >= MIN_FOOTER_COLS && self.rows >= MIN_FOOTER_ROWS
    }
}

fn env_dimension(name: &str) -> Option<usize> {
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&value| value > 0)
}

#[cfg(unix)]
fn query_ioctl_size() -> Option<TerminalSize> {
    use std::mem::MaybeUninit;

    let mut winsize = MaybeUninit::<libc::winsize>::zeroed();
    // SAFETY: `ioctl(TIOCGWINSZ)` writes a valid `libc::winsize` when it returns 0.
    let status =
        unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, winsize.as_mut_ptr()) };
    if status != 0 {
        return None;
    }

    // SAFETY: `status == 0` guarantees `winsize` was initialized by the kernel.
    let winsize = unsafe { winsize.assume_init() };
    if winsize.ws_col == 0 || winsize.ws_row == 0 {
        return None;
    }

    Some(TerminalSize {
        cols: usize::from(winsize.ws_col),
        rows: usize::from(winsize.ws_row),
    })
}

#[cfg(not(unix))]
fn query_ioctl_size() -> Option<TerminalSize> {
    None
}

/// Manages an append-only permanent scrollback region above an ephemeral live footer.
///
/// Permanent lines are always written above the live footer so completed output stays
/// in native terminal scrollback and is never redrawn or lost when output exceeds
/// terminal height.
pub struct TerminalSurface {
    is_interactive: bool,
    rendered_footer_lines: usize,
    last_cols: Option<usize>,
}

impl TerminalSurface {
    pub fn new(is_interactive: bool) -> Self {
        Self {
            is_interactive,
            rendered_footer_lines: 0,
            last_cols: None,
        }
    }

    pub fn is_interactive(&self) -> bool {
        self.is_interactive
    }

    pub fn write_permanent(
        &mut self,
        writer: &mut dyn Write,
        permanent_lines: &[String],
        footer_lines: &[String],
        size: TerminalSize,
    ) {
        if !self.is_interactive {
            for line in permanent_lines {
                let _ = writeln!(writer, "{line}");
            }
            let _ = writer.flush();
            return;
        }

        let mut frame = String::new();
        frame.push_str(SYNC_START);
        self.append_clear_for_size(&mut frame, Some(size.cols));

        for line in permanent_lines {
            frame.push_str(line);
            frame.push('\n');
        }

        self.append_footer(&mut frame, footer_lines, size);
        frame.push_str(SYNC_END);

        let _ = writer.write_all(frame.as_bytes());
        let _ = writer.flush();
    }

    pub fn render_footer(
        &mut self,
        writer: &mut dyn Write,
        footer_lines: &[String],
        size: TerminalSize,
    ) {
        if !self.is_interactive {
            return;
        }

        let effective_footer = if size.supports_footer() {
            footer_lines
        } else {
            &[]
        };

        if self.rendered_footer_lines == 0 && effective_footer.is_empty() {
            return;
        }

        let mut frame = String::new();
        frame.push_str(SYNC_START);
        self.append_clear_for_size(&mut frame, Some(size.cols));
        self.append_footer(&mut frame, effective_footer, size);
        frame.push_str(SYNC_END);

        let _ = writer.write_all(frame.as_bytes());
        let _ = writer.flush();
    }

    pub fn clear_footer(&mut self, writer: &mut dyn Write) {
        if !self.is_interactive || self.rendered_footer_lines == 0 {
            return;
        }

        let mut frame = String::new();
        frame.push_str(SYNC_START);
        self.append_clear_for_size(&mut frame, None);
        frame.push_str(SYNC_END);

        let _ = writer.write_all(frame.as_bytes());
        let _ = writer.flush();
    }

    fn append_clear_for_size(&mut self, frame: &mut String, current_cols: Option<usize>) {
        if self.rendered_footer_lines == 0 {
            return;
        }

        // If the terminal width changed since the previous footer render, reflow may
        // have altered how many physical rows the old footer spans. Avoid moving up
        // into permanent scrollback; clear from the current row instead.
        let width_changed = current_cols
            .zip(self.last_cols)
            .is_some_and(|(now, prev)| now != prev);
        if width_changed {
            frame.push_str("\r\x1b[J");
        } else {
            let _ = write!(frame, "\x1b[{}A\r\x1b[J", self.rendered_footer_lines);
        }
        self.rendered_footer_lines = 0;
    }

    fn append_footer(&mut self, frame: &mut String, footer_lines: &[String], size: TerminalSize) {
        if !size.supports_footer() || footer_lines.is_empty() {
            self.rendered_footer_lines = 0;
            self.last_cols = Some(size.cols);
            return;
        }

        // Cap visible footer height below terminal height and width below terminal
        // columns so live lines never scroll or autowrap and invalidate cursor-up math.
        let max_rows = size.rows.saturating_sub(1);
        let max_line_width = size.cols.saturating_sub(1).max(1);
        let visible = &footer_lines[..footer_lines.len().min(max_rows)];
        for line in visible {
            frame.push_str(&truncate_ansi(line, max_line_width));
            frame.push('\n');
        }
        self.rendered_footer_lines = visible.len();
        self.last_cols = Some(size.cols);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STD_SIZE: TerminalSize = TerminalSize { cols: 80, rows: 24 };

    #[test]
    fn non_interactive_surface_emits_plain_permanent_lines_and_skips_footer() {
        let mut surface = TerminalSurface::new(false);
        let mut buffer = Vec::new();

        surface.render_footer(&mut buffer, &["spinner".to_owned()], STD_SIZE);
        assert_eq!(buffer, Vec::<u8>::new());

        surface.write_permanent(
            &mut buffer,
            &["  ✓ mauville".to_owned()],
            &["  ⠋ fortree".to_owned()],
            STD_SIZE,
        );

        assert_eq!(String::from_utf8(buffer).unwrap(), "  ✓ mauville\n");
    }

    #[test]
    fn interactive_surface_clears_exact_previous_footer_height() {
        let mut surface = TerminalSurface::new(true);
        let mut buffer = Vec::new();
        let size = TerminalSize { cols: 40, rows: 24 };

        surface.render_footer(
            &mut buffer,
            &["line one".to_owned(), "line two".to_owned()],
            size,
        );
        buffer.clear();

        surface.write_permanent(
            &mut buffer,
            &["permanent".to_owned()],
            &["only one".to_owned()],
            size,
        );

        let rendered = String::from_utf8(buffer).unwrap();
        assert!(rendered.starts_with("\x1b[?2026h\x1b[2A\r\x1b[Jpermanent\nonly one\n\x1b[?2026l"));

        buffer = Vec::new();
        surface.clear_footer(&mut buffer);
        assert_eq!(
            String::from_utf8(buffer).unwrap(),
            "\x1b[?2026h\x1b[1A\r\x1b[J\x1b[?2026l"
        );
    }

    #[test]
    fn interactive_footer_clamps_lines_and_suppresses_tiny_terminals() {
        let mut surface = TerminalSurface::new(true);
        let mut buffer = Vec::new();

        // Below minimum width, footer is suppressed entirely so it cannot wrap.
        surface.render_footer(
            &mut buffer,
            &["abcdefghijklmnopqrstuvwxyz".to_owned()],
            TerminalSize { cols: 12, rows: 24 },
        );
        assert_eq!(buffer, Vec::<u8>::new());

        // Above minimum width, lines truncate to cols - 1.
        surface.render_footer(
            &mut buffer,
            &["abcdefghijklmnopqrstuvwxyz".to_owned()],
            TerminalSize { cols: 20, rows: 24 },
        );
        let rendered = String::from_utf8(buffer).unwrap();
        assert!(rendered.contains("abcdefghijklmnopqr…\n"));
    }

    #[test]
    fn interactive_surface_skips_cursor_up_when_terminal_width_changes() {
        let mut surface = TerminalSurface::new(true);
        let mut buffer = Vec::new();

        surface.render_footer(
            &mut buffer,
            &["line one".to_owned(), "line two".to_owned()],
            TerminalSize { cols: 80, rows: 24 },
        );
        buffer.clear();

        surface.render_footer(
            &mut buffer,
            &["line one".to_owned()],
            TerminalSize { cols: 40, rows: 24 },
        );

        let rendered = String::from_utf8(buffer).unwrap();
        assert!(rendered.starts_with("\x1b[?2026h\r\x1b[Jline one\n\x1b[?2026l"));
    }
}
