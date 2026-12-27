use super::style::sanitize_text;

/// Structured events parsed from `nix copy --log-format raw` stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyEvent {
    TotalPaths(u64),
    CopyingPath(String),
    Other(String),
}

/// Live progress snapshot suitable for rendering on a single terminal line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveProgress {
    /// Free-form stage text, e.g. `"activating (switch)"`.
    Stage(String),
    /// Determinate progress with counts and optional current item name.
    Metered {
        label: String,
        completed: u64,
        total: u64,
        detail: Option<String>,
    },
}

/// Tracks `nix copy` stderr output into clean path progress and final counts.
#[derive(Debug, Default)]
pub struct CopyTracker {
    total_paths: Option<u64>,
    copied_paths: u64,
    current_path: Option<String>,
}

impl CopyTracker {
    pub fn ingest(&mut self, line: &str) -> CopyUpdate {
        match parse_copy_line(line) {
            CopyEvent::TotalPaths(total) => {
                self.total_paths = Some(total);
                CopyUpdate {
                    live: self.snapshot(),
                    milestone: Some(format!("copying {total} paths")),
                }
            }
            CopyEvent::CopyingPath(name) => {
                self.copied_paths += 1;
                self.current_path = Some(name);
                CopyUpdate {
                    live: self.snapshot(),
                    milestone: None,
                }
            }
            CopyEvent::Other(message) => {
                let progress = if self.total_paths.is_some() {
                    self.snapshot()
                } else {
                    LiveProgress::Stage(message)
                };
                CopyUpdate {
                    live: progress,
                    milestone: None,
                }
            }
        }
    }

    pub fn copied_paths(&self) -> u64 {
        self.copied_paths
    }

    fn snapshot(&self) -> LiveProgress {
        if let Some(total) = self.total_paths {
            LiveProgress::Metered {
                label: "copying".to_owned(),
                completed: self.copied_paths.min(total),
                total,
                detail: self.current_path.clone(),
            }
        } else if let Some(path) = &self.current_path {
            LiveProgress::Stage(format!("copying {path}"))
        } else {
            LiveProgress::Stage("copying closure".to_owned())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyUpdate {
    pub live: LiveProgress,
    pub milestone: Option<String>,
}

/// Extract a concise package or derivation name from a Nix store path.
pub fn extract_store_name(path: &str) -> &str {
    let trimmed = path.trim().trim_matches('\'').trim_matches('"');
    let without_store = trimmed.strip_prefix("/nix/store/").unwrap_or(trimmed);
    let without_hash = strip_nix_hash_prefix(without_store);
    without_hash.strip_suffix(".drv").unwrap_or(without_hash)
}

fn strip_nix_hash_prefix(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes.len() > 33
        && bytes[32] == b'-'
        && bytes[..32]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        &text[33..]
    } else {
        text
    }
}

pub fn parse_copy_line(line: &str) -> CopyEvent {
    let cleaned = sanitize_text(line);
    let trimmed = cleaned.trim();

    if let Some(rest) = trimmed.strip_prefix("copying path ") {
        if let Some(path) = extract_single_quoted(rest) {
            return CopyEvent::CopyingPath(extract_store_name(path).to_owned());
        }
    }

    if let Some(rest) = trimmed.strip_prefix("copying ") {
        if let Some(count) = parse_leading_count(rest, &[" path", " paths"]) {
            return CopyEvent::TotalPaths(count);
        }
    }

    CopyEvent::Other(trimmed.to_owned())
}

fn extract_single_quoted(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('\'')?;
    let end = rest.find('\'')?;
    Some(&rest[..end])
}

fn parse_leading_count(text: &str, suffixes: &[&str]) -> Option<u64> {
    let digits_end = text.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }

    let remainder = &text[digits_end..];
    if suffixes.iter().any(|suffix| remainder.starts_with(suffix)) {
        text[..digits_end].parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_store_name_strips_store_hash_and_drv_suffix() {
        assert_eq!(
            extract_store_name("/nix/store/0123456789abcdefghijklmnopqrstuv-linux-6.12.9"),
            "linux-6.12.9"
        );
        assert_eq!(
            extract_store_name(
                "/nix/store/0123456789abcdefghijklmnopqrstuv-nixos-system-mauville.drv"
            ),
            "nixos-system-mauville"
        );
        assert_eq!(extract_store_name("plain-name"), "plain-name");
    }

    #[test]
    fn copy_tracker_counts_paths_and_emits_initial_milestone() {
        let mut tracker = CopyTracker::default();

        let total = tracker.ingest("copying 14 paths...");
        assert_eq!(total.milestone.as_deref(), Some("copying 14 paths"));
        assert_eq!(
            total.live,
            LiveProgress::Metered {
                label: "copying".to_owned(),
                completed: 0,
                total: 14,
                detail: None,
            }
        );

        let first = tracker.ingest(
            "copying path '/nix/store/0123456789abcdefghijklmnopqrstuv-linux-6.12.9' to 'ssh-ng://root@host'...",
        );
        assert_eq!(first.milestone, None);
        assert_eq!(tracker.copied_paths(), 1);
        assert_eq!(
            first.live,
            LiveProgress::Metered {
                label: "copying".to_owned(),
                completed: 1,
                total: 14,
                detail: Some("linux-6.12.9".to_owned()),
            }
        );
    }

    #[test]
    fn copy_parser_strips_ansi_escapes_and_control_characters() {
        assert_eq!(
            parse_copy_line("\x1b[31mcopying 4 paths...\x1b[0m"),
            CopyEvent::TotalPaths(4)
        );
        assert_eq!(
            parse_copy_line("\x1b[33mwarning:\tdirty tree\x1b[0m"),
            CopyEvent::Other("warning: dirty tree".to_owned())
        );
    }
}
