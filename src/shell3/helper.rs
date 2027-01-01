//! Shared native helper admission, input and changed-cell painting.
use super::tui::{self, Frontend};
use crate::shell3::MatrixTarget;
use alloc::{format, string::String, vec::Vec};

const GO: [char; 9] = ['⣿', '⣾', '⣽', '⣻', '⢿', '⡿', '⣟', '⣯', '⣷'];
pub(super) fn spinner(now: u64) -> char {
    GO[(now / 100_000_000 % GO.len() as u64) as usize]
}
pub(super) fn reverse_spinner(now: u64) -> char {
    GO[(GO.len() - (now / 100_000_000 % GO.len() as u64) as usize) % GO.len()]
}

/// Count finite work, rather than the lifetime or selection of its menu.
pub(super) struct Work;
impl Work {
    pub(super) fn new(_: &MatrixTarget) -> Self {
        Self
    }
}

/// Prefer E-core workers so Shell3 helpers stay off P-core VMX Hull lanes.
pub(super) fn pick_spawner() -> Option<crate::workers::WorkerSpawner> {
    crate::workers::pick_eff_background_spawner_with_slot()
        .map(|(_, _, spawner)| spawner)
        .or_else(crate::workers::pick_background_spawner)
}

/// A parked helper is reused; only a new lease needs a worker task.
pub(super) fn admit(
    name: &str,
    frontend: Frontend,
) -> Result<Option<(MatrixTarget, crate::workers::WorkerSpawner)>, String> {
    if tui::native_slot(name) {
        tui::request(frontend, name).map_err(String::from)?;
        return Ok(None);
    }
    let spawner = pick_spawner().ok_or("No background worker is ready.")?;
    if super::matrix_slots().lock().ids.iter().any(|id| id == name) {
        return Err("Helper slot is occupied.".into());
    }
    let generation = super::MatrixSlots::ensure_named(name);
    let target =
        MatrixTarget::from_lease(super::MatrixSlotLease::from_identity(name.into(), generation));
    if let Err(error) = tui::attach_native(frontend, &target) {
        super::MatrixSlots::drop_slot(Some(name));
        return Err(error);
    }
    Ok(Some((target, spawner)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Up,
    Down,
    Choose,
    Quit,
    Click(usize),
}
#[derive(Default)]
pub(super) struct Input {
    sequence: Vec<u8>,
    escape_at: u64,
    after_cr: bool,
}
impl Input {
    pub(super) fn in_sequence(&self) -> bool {
        !self.sequence.is_empty()
    }
    pub(super) fn feed(&mut self, bytes: &[u8], now: u64) -> Vec<Action> {
        self.feed_cells(bytes, now)
            .into_iter()
            .map(|(action, _)| action)
            .collect()
    }
    /// Column coordinates let a row expose a separate action tag.
    pub(super) fn feed_cells(&mut self, bytes: &[u8], now: u64) -> Vec<(Action, Option<usize>)> {
        let mut actions = Vec::new();
        for &byte in bytes {
            if !self.sequence.is_empty() {
                if self.sequence.len() == 1 && !matches!(byte, b'[' | b'O') {
                    self.sequence.clear();
                    actions.push((Action::Quit, None));
                    continue;
                }
                self.sequence.push(byte);
                if self.sequence.len() > 2 && (0x40..=0x7e).contains(&byte) {
                    if let Some(action) = decode_cell_sequence(&self.sequence) {
                        actions.push(action);
                    }
                    self.sequence.clear();
                } else if self.sequence.len() > 64 {
                    self.sequence.clear();
                }
                continue;
            }
            if byte == b'\n' && self.after_cr {
                self.after_cr = false;
                continue;
            }
            self.after_cr = byte == b'\r';
            let action = match byte {
                27 => {
                    self.sequence.push(byte);
                    self.escape_at = now;
                    None
                }
                b'k' => Some(Action::Up),
                b'j' => Some(Action::Down),
                b'\r' | b'\n' => Some(Action::Choose),
                b'q' | b'h' | 3 => Some(Action::Quit),
                _ => None,
            };
            if let Some(action) = action {
                actions.push((action, None));
            }
        }
        actions
    }
    pub(super) fn timeout(&mut self, now: u64) -> Option<Action> {
        if !self.sequence.is_empty() && now.saturating_sub(self.escape_at) >= 75_000_000 {
            let lone_escape = self.sequence.len() == 1;
            self.sequence.clear();
            return lone_escape.then_some(Action::Quit);
        }
        None
    }
}
fn decode_cell_sequence(bytes: &[u8]) -> Option<(Action, Option<usize>)> {
    match bytes {
        b"\x1b[A" | b"\x1bOA" => Some((Action::Up, None)),
        b"\x1b[B" | b"\x1bOB" => Some((Action::Down, None)),
        b"\x1b[D" | b"\x1bOD" => Some((Action::Quit, None)),
        _ => {
            let report = bytes.strip_prefix(b"\x1b[<")?;
            if report.last() != Some(&b'M') {
                return None;
            } // no release/double trigger
            let text = core::str::from_utf8(&report[..report.len() - 1]).ok()?;
            let mut fields = text.split(';');
            let button = fields.next()?.parse::<u16>().ok()?;
            let col = fields.next()?.parse::<usize>().ok()?.checked_sub(1)?;
            let row = fields.next()?.parse::<usize>().ok()?.checked_sub(1)?;
            if fields.next().is_some() {
                return None;
            }
            match button & !28 {
                0 => Some((Action::Click(row), Some(col))),
                64 => Some((Action::Up, None)),
                65 => Some((Action::Down, None)),
                _ => None,
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Screen {
    previous: Vec<Vec<char>>,
    bold_rows: Vec<bool>,
    geometry: (usize, usize),
}
impl Screen {
    pub(super) fn invalidate(&mut self) {
        for row in &mut self.previous {
            row.fill(' ');
        }

        self.geometry = (0, 0);
    }
    /// Blank padding erases shrinking text. ANSI positions use glyph columns,
    /// so UTF-8 bars and arrows never turn byte offsets into cursor positions.
    pub(super) fn diff(&mut self, lines: &[String], cols: usize, rows: usize) -> String {
        self.diff_bold(lines, cols, rows, &[])
    }

    fn diff_bold(&mut self, lines: &[String], cols: usize, rows: usize, bold: &[usize]) -> String {
        let resized = self.geometry != (cols, rows);
        let mut output = String::new();
        if resized {
            output.push_str("\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[0m\x1b[2J");
            self.previous = alloc::vec![alloc::vec![' '; cols]; rows];
            self.bold_rows = alloc::vec![false; rows];
            self.geometry = (cols, rows);
        }
        for row in 0..rows {
            let mut current = alloc::vec![' '; cols];
            if let Some(line) = lines.get(row) {
                for (col, ch) in line.chars().take(cols).enumerate() {
                    current[col] = if ch.is_control() { ' ' } else { ch };
                }
            }
            let previous = &self.previous[row];
            let row_bold = bold.contains(&row);
            let style_changed = self.bold_rows[row] != row_bold;
            let mut col = 0;
            while col < cols {
                if !style_changed && current[col] == previous[col] {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < cols && (style_changed || current[col] != previous[col]) {
                    col += 1;
                }
                output.push_str(&format!("\x1b[{};{}H", row + 1, start + 1));
                if row_bold {
                    output.push_str("\x1b[1m");
                }
                output.extend(current[start..col].iter().copied());
                if row_bold {
                    output.push_str("\x1b[0m");
                }
            }
            self.previous[row] = current;
            self.bold_rows[row] = row_bold;
        }

        output
    }

    pub(super) fn paint_bold(
        &mut self,
        target: &MatrixTarget,
        lines: &[String],
        cols: usize,
        rows: usize,
        bold: &[usize],
    ) {
        let bytes = self.diff_bold(lines, cols, rows, bold);
        if !bytes.is_empty() {
            tui::native_write(target, bytes.as_bytes());
        }
    }
    pub(super) fn paint(
        &mut self,
        target: &MatrixTarget,
        lines: &[String],
        cols: usize,
        rows: usize,
    ) {
        let bytes = self.diff(lines, cols, rows);
        if !bytes.is_empty() {
            tui::native_write(target, bytes.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_rows_are_repainted_when_style_changes() {
        let mut screen = Screen::default();
        let lines = alloc::vec![String::from("Return")];
        let first = screen.diff_bold(&lines, 8, 1, &[0]);
        assert!(first.contains("\x1b[1mReturn"));
        assert!(screen.diff_bold(&lines, 8, 1, &[0]).is_empty());
        let normal = screen.diff_bold(&lines, 8, 1, &[]);
        assert!(normal.contains("Return"));
        assert!(!normal.contains("\x1b[1m"));
    }
}
