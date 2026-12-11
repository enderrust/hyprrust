//! Clipboard history popup: rows come from `cliphist list` (populated on
//! open by a worker thread, never polled); activation pipes
//! `cliphist decode <id>` into `wl-copy`. Ingest (`wl-paste --watch
//! cliphist store`) is an external process, not the bar's job.

use std::sync::mpsc;

use crate::{actions, config::PopupConfig, state::State};

/// Default number of history rows kept (popup `max_clips` overrides).
pub(crate) const DEFAULT_MAX_CLIPS: usize = 50;
const MAX_LABEL_CHARS: usize = 100;

#[derive(Clone, Debug)]
pub(crate) struct ClipboardEntry {
    pub(crate) id: u64,
    pub(crate) label: String,
}

/// Clipboard popup state kept on `State`. The channel carries raw
/// `cliphist list` lines from the populate worker to the event loop.
pub(crate) struct ClipboardState {
    pub(crate) entries: Vec<ClipboardEntry>,
    pub(crate) rows: Vec<String>,
    bound: usize,
    pending: bool,
    results: mpsc::Receiver<Vec<String>>,
    sender: mpsc::Sender<Vec<String>>,
}

impl Default for ClipboardState {
    fn default() -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            entries: Vec::new(),
            rows: Vec::new(),
            bound: DEFAULT_MAX_CLIPS,
            pending: false,
            results,
            sender,
        }
    }
}

impl ClipboardState {
    /// Applies popup settings (`None` spec = built-in defaults).
    pub(crate) fn configure(&mut self, spec: Option<&PopupConfig>) {
        self.bound = spec
            .and_then(|s| s.max_clips)
            .unwrap_or(DEFAULT_MAX_CLIPS)
            .max(1);
    }

    /// Starts a populate worker unless one is already running. A
    /// result that landed while the popup was closed is drained
    /// first, so a reopen never waits on (or settles for) a stale
    /// snapshot with `pending` stuck true.
    pub(crate) fn request_refresh(&mut self) {
        if self.pending {
            self.drain();
            if self.pending {
                return;
            }
        }
        self.pending = true;
        let sender = self.sender.clone();
        // Sized so `bound` long previews cannot truncate each other.
        let cap = (self.bound * 4096).clamp(64 * 1024, 1024 * 1024);
        std::thread::spawn(move || {
            let lines = actions::capture_lines_sized("cliphist list", cap).unwrap_or_default();
            let _ = sender.send(lines);
        });
    }

    /// Applies a finished populate. Returns true when rows changed.
    pub(crate) fn drain(&mut self) -> bool {
        let mut latest = None;
        while let Ok(lines) = self.results.try_recv() {
            self.pending = false;
            latest = Some(lines);
        }
        let Some(lines) = latest else {
            return false;
        };
        self.entries = parse_entries(&lines, self.bound);
        let rows: Vec<String> = self.entries.iter().map(|e| e.label.clone()).collect();
        let changed = rows != self.rows;
        self.rows = rows;
        changed
    }
}

/// Parses `cliphist list` output (`<id>\t<description>` per line), keeping
/// at most `bound` valid entries. Malformed lines are skipped, never
/// shown: their ids cannot be trusted for `decode`.
pub(crate) fn parse_entries(lines: &[String], bound: usize) -> Vec<ClipboardEntry> {
    let mut entries = Vec::new();
    for line in lines {
        if entries.len() >= bound {
            break;
        }
        let Some((id_text, label)) = line.split_once('\t') else {
            continue;
        };
        let Ok(id) = id_text.trim().parse::<u64>() else {
            continue;
        };
        let label = label.trim();
        let label = if label.is_empty() {
            "[item]".to_string()
        } else if label.chars().count() > MAX_LABEL_CHARS {
            let cut: String = label.chars().take(MAX_LABEL_CHARS).collect();
            format!("{cut}…")
        } else {
            label.to_string()
        };
        entries.push(ClipboardEntry { id, label });
    }
    entries
}

/// Shell pipeline restoring history entry `id` to the clipboard. The id
/// is a parsed integer, so interpolation cannot inject shell syntax.
/// Decode goes to a temp file first: a failed decode must not run
/// `wl-copy` on empty stdin and silently clear the clipboard.
pub(crate) fn decode_command(id: u64) -> String {
    format!("F=$(mktemp) && cliphist decode {id} > \"$F\" && wl-copy < \"$F\"; rm -f \"$F\"")
}

/// Restores the entry shown at `row`. Returns true when one was restored.
pub(crate) fn activate(state: &State, row: usize) -> bool {
    let Some(entry) = state.clipboard.entries.get(row) else {
        return false;
    };
    actions::spawn_shell(&decode_command(entry.id));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_id_and_label() {
        let entries = parse_entries(&lines(&["3\tsecond clip", "2\tfirst clip"]), 50);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, 3);
        assert_eq!(entries[0].label, "second clip");
    }

    #[test]
    fn bounded_and_skips_malformed() {
        let entries = parse_entries(
            &lines(&["x\tbad id", "no tab here", "1\tone", "2\ttwo", "3\tthree"]),
            2,
        );
        assert_eq!(entries.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn long_labels_truncate_and_empty_label_marks() {
        let long = format!("7\t{}", "x".repeat(200));
        let entries = parse_entries(&[long, "8\t".to_string()], 50);
        assert_eq!(entries[0].label.chars().count(), MAX_LABEL_CHARS + 1);
        assert!(entries[0].label.ends_with('…'));
        assert_eq!(entries[1].label, "[item]");
    }

    #[test]
    fn decode_command_is_numeric_only() {
        assert_eq!(
            decode_command(42),
            "F=$(mktemp) && cliphist decode 42 > \"$F\" && wl-copy < \"$F\"; rm -f \"$F\""
        );
    }
}
