#![no_std]

extern crate alloc;

pub mod program_status;
pub mod cell_outlines;
pub mod edit_life;
pub mod emoji_cell;
mod font_scale;
pub mod tab_label_cell;
pub mod tab_labels;

use alloc::{string::String, vec, vec::Vec};

const TAB_WIDTH: usize = 8;
const MAX_CSI_BYTES: usize = 128;
const MAX_OSC_BYTES: usize = 768;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub col: usize,
    pub row: usize,
    pub visible: bool,
}

/// Mouse preferences belong to an app's terminal, not to the host shell.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MouseOptions {
    pub tracking: MouseTracking,
    pub encoding: MouseEncoding,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseTracking {
    #[default]
    Off,
    Buttons,
    Drag,
    Any,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseEncoding {
    #[default]
    Legacy,
    Urxvt,
    Sgr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl MouseButton {
    const fn protocol_code(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParserState {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

/// A terminal color suitable for direct renderer consumption.
///
/// Indexed values use the conventional 256-color terminal palette. Values
/// `0..=7` are standard ANSI colors and `8..=15` are their bright variants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb {
        red: u8,
        green: u8,
        blue: u8,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellStyle {
    pub foreground: TerminalColor,
    pub background: TerminalColor,
    pub bold: bool,
    pub underline: bool,
    pub reversed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cell {
    pub glyph: char,
    pub style: CellStyle,
}

impl Cell {
    const fn blank() -> Self {
        Self {
            glyph: ' ',
            style: CellStyle {
                foreground: TerminalColor::Default,
                background: TerminalColor::Default,
                bold: false,
                underline: false,
                reversed: false,
            },
        }
    }
}

struct SynchronizedScreen {
    cells: Vec<Cell>,
    cursor: Cursor,
    edit_life: Option<edit_life::EditLife>,
    cell_outlines: cell_outlines::CellOutlines,
    font_scale: Option<u32>,
    tab_labels: Vec<tab_labels::TabLabel>,
}

/// A compact, fixed-cell terminal screen for the UI4 shell frontend.
///
/// Every Unicode scalar occupies exactly one cell. Foreground, background,
/// bold, underline, and reverse-video SGR state is captured on each written cell; unsupported
/// styling remains ignored.
pub struct Terminal {
    cols: usize,
    rows: usize,
    cells: Vec<Cell>,
    current_style: CellStyle,
    cursor_col: usize,
    cursor_row: usize,
    saved_col: usize,
    saved_row: usize,
    cursor_visible: bool,
    pending_wrap: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    parser_state: ParserState,
    csi_buf: Vec<u8>,
    csi_overflow: bool,
    osc_buf: Vec<u8>,
    osc_overflow: bool,
    edit_life: Option<edit_life::EditLife>,
    cell_outlines: cell_outlines::CellOutlines,
    font_scale: Option<u32>,
    tab_labels: Vec<tab_labels::TabLabel>,
    synchronized: Option<SynchronizedScreen>,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    responses: Vec<u8>,
    mouse_normal_tracking: bool,
    mouse_button_tracking: bool,
    mouse_any_tracking: bool,
    mouse_sgr_encoding: bool,
    mouse_urxvt_encoding: bool,
    dirty: bool,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: vec![Cell::blank(); cols.saturating_mul(rows)],
            current_style: CellStyle::default(),
            cursor_col: 0,
            cursor_row: 0,
            saved_col: 0,
            saved_row: 0,
            cursor_visible: true,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            parser_state: ParserState::Ground,
            csi_buf: Vec::new(),
            csi_overflow: false,
            osc_buf: Vec::new(),
            osc_overflow: false,
            edit_life: None,
            cell_outlines: cell_outlines::CellOutlines::default(),
            font_scale: None,
            tab_labels: Vec::new(),
            synchronized: None,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            responses: Vec::new(),
            mouse_normal_tracking: false,
            mouse_button_tracking: false,
            mouse_any_tracking: false,
            mouse_sgr_encoding: false,
            mouse_urxvt_encoding: false,
            dirty: true,
        }
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// Return the row-major screen cells. Use `dimensions` to split rows.
    pub fn cells(&self) -> &[Cell] {
        self.synchronized.as_ref().map_or(&self.cells, |screen| &screen.cells)
    }

    pub fn edit_life(&self) -> Option<&edit_life::EditLife> {
        match self.synchronized.as_ref() {
            Some(screen) => screen.edit_life.as_ref(),
            None => self.edit_life.as_ref(),
        }
    }

    pub fn cell_outlines(&self) -> cell_outlines::CellOutlines {
        self.synchronized.as_ref().map_or(self.cell_outlines, |screen| screen.cell_outlines)
    }

    pub fn clear_cell_outlines(&mut self) {
        if !self.cell_outlines.as_slice().is_empty() {
            self.cell_outlines = cell_outlines::CellOutlines::default();
            self.dirty = true;
        }
        if let Some(screen) = &mut self.synchronized {
            screen.cell_outlines = cell_outlines::CellOutlines::default();
        }
    }

    pub fn tab_labels(&self) -> &[tab_labels::TabLabel] {
        self.synchronized.as_ref().map_or(&self.tab_labels, |screen| &screen.tab_labels)
    }

    /// This terminal's committed font request. Scale 2 is the normal size;
    /// scales 1 through 8 cover 50% through 400%. Resizing preserves it.
    pub fn font_scale(&self) -> Option<u32> {
        match self.synchronized.as_ref() {
            Some(screen) => screen.font_scale,
            None => self.font_scale,
        }
    }

    pub fn cursor(&self) -> Cursor {
        if let Some(screen) = self.synchronized.as_ref() { return screen.cursor; }
        Cursor {
            col: self.cursor_col,
            row: self.cursor_row,
            visible: self.cursor_visible,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.synchronized.is_none() && self.dirty
    }

    pub fn take_dirty(&mut self) -> bool {
        if self.synchronized.is_some() { return false; }
        core::mem::replace(&mut self.dirty, false)
    }

    /// Take terminal-generated replies such as device attributes and cursor
    /// position reports. The frontend sends these back to the current direct
    /// handoff owner through the same channel as keyboard input.
    pub fn take_responses(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.responses)
    }

    pub fn mouse_button(
        &self,
        button: MouseButton,
        pressed: bool,
        col: usize,
        row: usize,
    ) -> Option<Vec<u8>> {
        if !self.mouse_tracking_enabled() {
            return None;
        }
        Some(self.encode_mouse(button.protocol_code(), !pressed, col, row))
    }

    pub fn mouse_motion(
        &self,
        held_button: Option<MouseButton>,
        col: usize,
        row: usize,
    ) -> Option<Vec<u8>> {
        if !self.mouse_any_tracking && !(self.mouse_button_tracking && held_button.is_some()) {
            return None;
        }
        let button = held_button.map_or(3, MouseButton::protocol_code);
        Some(self.encode_mouse(button | 32, false, col, row))
    }

    pub fn mouse_wheel(&self, upward: bool, col: usize, row: usize) -> Option<Vec<u8>> {
        if !self.mouse_tracking_enabled() {
            return None;
        }
        Some(self.encode_mouse(if upward { 64 } else { 65 }, false, col, row))
    }

    /// Return one fixed-width string per screen row, including trailing spaces.
    pub fn render_rows(&self) -> Vec<String> {
        let mut rendered = Vec::with_capacity(self.rows);
        for row in 0..self.rows {
            let start = row * self.cols;
            let end = start + self.cols;
            rendered.push(
                self.cells()[start..end]
                    .iter()
                    .map(|cell| emoji_cell::plain_character(cell.glyph))
                    .collect(),
            );
        }
        rendered
    }

    /// Resize while retaining the overlapping top-left portion of the screen.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }

        let old_cols = self.cols;
        let old_rows = self.rows;
        let old_cells = core::mem::take(&mut self.cells);
        let mut cells = vec![Cell::blank(); cols.saturating_mul(rows)];
        let copy_cols = old_cols.min(cols);
        let copy_rows = old_rows.min(rows);
        for row in 0..copy_rows {
            let old_start = row * old_cols;
            let new_start = row * cols;
            cells[new_start..new_start + copy_cols]
                .copy_from_slice(&old_cells[old_start..old_start + copy_cols]);
        }

        self.cols = cols;
        self.rows = rows;
        self.cells = cells;
        self.cursor_col = self.cursor_col.min(cols - 1);
        self.cursor_row = self.cursor_row.min(rows - 1);
        self.saved_col = self.saved_col.min(cols - 1);
        self.saved_row = self.saved_row.min(rows - 1);
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.reset_parser();
        self.edit_life = None;
        self.clear_cell_outlines();
        self.synchronized = None;
        self.tab_labels.clear();
        self.dirty = true;
    }

    /// Clear the screen and all parser/cursor state without changing its size.
    pub fn reset(&mut self) {
        self.edit_life = None;
        self.clear_cell_outlines();
        self.tab_labels.clear();
        self.font_scale = None;
        self.synchronized = None;
        self.cells.fill(Cell::blank());
        self.current_style = CellStyle::default();
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.saved_col = 0;
        self.saved_row = 0;
        self.cursor_visible = true;
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.reset_parser();
        self.responses.clear();
        self.mouse_normal_tracking = false;
        self.mouse_button_tracking = false;
        self.mouse_any_tracking = false;
        self.mouse_sgr_encoding = false;
        self.mouse_urxvt_encoding = false;
        self.dirty = true;
    }

    /// Ingest an arbitrary byte chunk. UTF-8 and escape sequences may span calls.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.feed_byte(byte);
        }
    }

    fn reset_parser(&mut self) {
        self.parser_state = ParserState::Ground;
        self.csi_buf.clear();
        self.csi_overflow = false;
        self.osc_buf.clear();
        self.osc_overflow = false;
        self.utf8_len = 0;
        self.utf8_expected = 0;
    }

    fn feed_byte(&mut self, byte: u8) {
        match self.parser_state {
            ParserState::Ground => self.feed_ground_byte(byte),
            ParserState::Escape => self.feed_escape_byte(byte),
            ParserState::Csi => self.feed_csi_byte(byte),
            ParserState::Osc => match byte {
                0x07 => {
                    self.finish_osc();
                    self.parser_state = ParserState::Ground;
                }
                0x1b => self.parser_state = ParserState::OscEscape,
                _ if self.osc_buf.len() < MAX_OSC_BYTES => self.osc_buf.push(byte),
                _ => self.osc_overflow = true,
            },
            ParserState::OscEscape => match byte {
                b'\\' | 0x07 => {
                    self.finish_osc();
                    self.parser_state = ParserState::Ground;
                }
                0x1b => {}
                _ => self.parser_state = ParserState::Osc,
            },
        }
    }

    fn feed_ground_byte(&mut self, byte: u8) {
        if self.utf8_expected != 0 {
            if byte & 0xc0 == 0x80 {
                self.utf8_buf[self.utf8_len] = byte;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    let ch = core::str::from_utf8(&self.utf8_buf[..self.utf8_len])
                        .ok()
                        .and_then(|text| text.chars().next())
                        .unwrap_or('\u{fffd}');
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.put_char(ch);
                }
                return;
            }

            self.utf8_len = 0;
            self.utf8_expected = 0;
            self.put_char('\u{fffd}');
            // The non-continuation byte may itself begin text or a control
            // sequence, so process it again after closing the malformed scalar.
        }

        match byte {
            0x1b => self.parser_state = ParserState::Escape,
            b'\r' => self.carriage_return(),
            b'\n' | 0x0b | 0x0c => self.line_feed(),
            0x08 => self.backspace(),
            b'\t' => self.horizontal_tab(),
            0x00..=0x1f | 0x7f => {}
            0x20..=0x7e => self.put_char(byte as char),
            0xc2..=0xdf => self.begin_utf8(byte, 2),
            0xe0..=0xef => self.begin_utf8(byte, 3),
            0xf0..=0xf4 => self.begin_utf8(byte, 4),
            _ => self.put_char('\u{fffd}'),
        }
    }

    fn begin_utf8(&mut self, byte: u8, expected: usize) {
        self.utf8_buf[0] = byte;
        self.utf8_len = 1;
        self.utf8_expected = expected;
    }

    fn feed_escape_byte(&mut self, byte: u8) {
        self.parser_state = ParserState::Ground;
        match byte {
            b'[' => {
                self.csi_buf.clear();
                self.csi_overflow = false;
                self.parser_state = ParserState::Csi;
            }
            b']' => {
                self.osc_buf.clear();
                self.osc_overflow = false;
                self.parser_state = ParserState::Osc;
            }
            b'7' => {
                self.saved_col = self.cursor_col;
                self.saved_row = self.cursor_row;
            }
            b'8' => self.restore_cursor(),
            b'D' => self.line_feed(),
            b'E' => {
                self.line_feed();
                self.carriage_return();
            }
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            0x1b => self.parser_state = ParserState::Escape,
            _ => {}
        }
    }

    fn feed_csi_byte(&mut self, byte: u8) {
        match byte {
            0x40..=0x7e => {
                if !self.csi_overflow {
                    self.execute_csi(byte);
                }
                self.csi_buf.clear();
                self.csi_overflow = false;
                self.parser_state = ParserState::Ground;
            }
            0x1b => {
                self.csi_buf.clear();
                self.csi_overflow = false;
                self.parser_state = ParserState::Escape;
            }
            0x18 | 0x1a => {
                self.csi_buf.clear();
                self.csi_overflow = false;
                self.parser_state = ParserState::Ground;
            }
            0x20..=0x3f => {
                if self.csi_buf.len() < MAX_CSI_BYTES {
                    self.csi_buf.push(byte);
                } else {
                    self.csi_overflow = true;
                }
            }
            _ => {}
        }
    }

    fn finish_osc(&mut self) {
        if !self.osc_overflow
            && tab_labels::update(&self.osc_buf, &mut self.tab_labels, self.cols, self.rows)
        {
            self.dirty = true;
        }
        if !self.osc_overflow
            && let Some(scale) = font_scale::parse(&self.osc_buf)
            && self.font_scale != Some(scale)
        {
            self.font_scale = Some(scale);
            self.dirty = true;
        }
        if !self.osc_overflow
            && let Some(report) = edit_life::parse(&self.osc_buf)
            && self.edit_life.as_ref() != Some(&report)
        {
            self.edit_life = Some(report);
            self.dirty = true;
        }
        if !self.osc_overflow
            && let Some(report) = cell_outlines::parse(&self.osc_buf, self.cols, self.rows)
            && self.cell_outlines != report
        {
            self.cell_outlines = report;
            self.dirty = true;
        }
        self.osc_buf.clear();
        self.osc_overflow = false;
    }

    fn execute_csi(&mut self, final_byte: u8) {
        let Some((private, params)) = parse_csi_params(&self.csi_buf) else {
            return;
        };
        // DEC private modes have their own namespace. In particular, Kitty's
        // CSI ? u query must not be mistaken for ANSI cursor restore (CSI u).
        if private && !matches!(final_byte, b'h' | b'l') {
            return;
        }
        self.pending_wrap = false;
        match final_byte {
            b'@' => self.insert_chars(count_param(&params)),
            b'A' => self.move_cursor_vertical(-cursor_count(&params)),
            b'B' => self.move_cursor_vertical(cursor_count(&params)),
            b'C' => self.move_cursor_horizontal(cursor_count(&params)),
            b'D' => self.move_cursor_horizontal(-cursor_count(&params)),
            b'E' => {
                self.move_cursor_vertical(cursor_count(&params));
                self.carriage_return();
            }
            b'F' => {
                self.move_cursor_vertical(-cursor_count(&params));
                self.carriage_return();
            }
            b'G' => {
                let col = position_param(&params, 0);
                self.set_cursor(self.cursor_row, col - 1);
            }
            b'H' | b'f' => {
                let row = position_param(&params, 0);
                let col = position_param(&params, 1);
                self.set_cursor(row - 1, col - 1);
            }
            b'd' => {
                let row = position_param(&params, 0);
                self.set_cursor(row - 1, self.cursor_col);
            }
            b'J' => self.erase_display(params.first().copied().unwrap_or(0)),
            b'K' => self.erase_line(params.first().copied().unwrap_or(0)),
            b'L' => self.insert_lines(count_param(&params)),
            b'M' => self.delete_lines(count_param(&params)),
            b'P' => self.delete_chars(count_param(&params)),
            b'S' => self.shift_lines_up(self.scroll_top, self.scroll_bottom, count_param(&params)),
            b'T' => {
                self.shift_lines_down(self.scroll_top, self.scroll_bottom, count_param(&params))
            }
            b'X' => self.erase_chars(count_param(&params)),
            b'r' if !private => self.set_scroll_region(&params),
            b's' => {
                self.saved_col = self.cursor_col;
                self.saved_row = self.cursor_row;
            }
            b'u' => self.restore_cursor(),
            b'h' | b'l' if private => self.set_private_modes(&params, final_byte == b'h'),
            // Device Status Report: answer a cursor-position query using the
            // terminal model's one-based coordinates.
            b'n' if !private && params.first().copied().unwrap_or(0) == 6 => {
                let response = alloc::format!(
                    "\x1b[{};{}R",
                    self.cursor_row.saturating_add(1),
                    self.cursor_col.saturating_add(1)
                );
                self.responses.extend_from_slice(response.as_bytes());
            }
            // Primary Device Attributes. VT100-with-advanced-video is a small,
            // conservative identity understood by terminal applications.
            b'c' if !private => self.responses.extend_from_slice(b"\x1b[?1;2c"),
            b'm' if !private => self.set_graphic_rendition(&params),
            // Remaining device-control sequences do not affect this model.
            b'n' | b'c' | b'q' | b'h' | b'l' => {}
            _ => {}
        }
    }

    fn set_graphic_rendition(&mut self, params: &[usize]) {
        if params.is_empty() {
            self.current_style = CellStyle::default();
            return;
        }

        let mut index = 0;
        while index < params.len() {
            match params[index] {
                0 => self.current_style = CellStyle::default(),
                1 => self.current_style.bold = true,
                4 => self.current_style.underline = true,
                7 => self.current_style.reversed = true,
                22 => self.current_style.bold = false,
                24 => self.current_style.underline = false,
                27 => self.current_style.reversed = false,
                30..=37 => {
                    self.current_style.foreground =
                        TerminalColor::Indexed((params[index] - 30) as u8);
                }
                39 => self.current_style.foreground = TerminalColor::Default,
                40..=47 => {
                    self.current_style.background =
                        TerminalColor::Indexed((params[index] - 40) as u8);
                }
                49 => self.current_style.background = TerminalColor::Default,
                90..=97 => {
                    self.current_style.foreground =
                        TerminalColor::Indexed((params[index] - 90 + 8) as u8);
                }
                100..=107 => {
                    self.current_style.background =
                        TerminalColor::Indexed((params[index] - 100 + 8) as u8);
                }
                38 | 48 => match params.get(index + 1).copied() {
                    Some(5) => {
                        if let Some(color) = params
                            .get(index + 2)
                            .and_then(|value| u8::try_from(*value).ok())
                        {
                            let color = TerminalColor::Indexed(color);
                            if params[index] == 38 {
                                self.current_style.foreground = color;
                            } else {
                                self.current_style.background = color;
                            }
                        }
                        index = index.saturating_add(2);
                    }
                    Some(2) => {
                        let rgb =
                            params
                                .get(index + 2..index + 5)
                                .and_then(|values| match values {
                                    [red, green, blue] => Some((
                                        u8::try_from(*red).ok()?,
                                        u8::try_from(*green).ok()?,
                                        u8::try_from(*blue).ok()?,
                                    )),
                                    _ => None,
                                });
                        if let Some((red, green, blue)) = rgb {
                            let color = TerminalColor::Rgb { red, green, blue };
                            if params[index] == 38 {
                                self.current_style.foreground = color;
                            } else {
                                self.current_style.background = color;
                            }
                        }
                        index = index.saturating_add(4);
                    }
                    _ => {}
                },
                _ => {}
            }
            index = index.saturating_add(1);
        }
    }

    fn set_cursor(&mut self, row: usize, col: usize) {
        self.cursor_row = row.min(self.rows - 1);
        self.cursor_col = col.min(self.cols - 1);
        self.dirty = true;
    }

    fn set_private_modes(&mut self, params: &[usize], enabled: bool) {
        for &mode in params {
            match mode {
                25 => {
                    if self.cursor_visible != enabled {
                        self.cursor_visible = enabled;
                        self.dirty = true;
                    }
                }
                1000 => self.mouse_normal_tracking = enabled,
                1002 => self.mouse_button_tracking = enabled,
                1003 => self.mouse_any_tracking = enabled,
                1006 => self.mouse_sgr_encoding = enabled,
                1015 => self.mouse_urxvt_encoding = enabled,
                47 | 1047 | 1049 if !enabled => {
                    if !self.tab_labels.is_empty() { self.dirty = true; self.tab_labels.clear(); }
                    if self.edit_life.take().is_some() { self.dirty = true; }
                    self.clear_cell_outlines();
                    if self.font_scale.take().is_some() { self.dirty = true; }
                    self.synchronized = None;
                }
                2026 => {
                    if enabled && self.synchronized.is_none() {
                        self.synchronized = Some(SynchronizedScreen {
                            cells: self.cells.clone(),
                            cursor: self.cursor(),
                            edit_life: self.edit_life.clone(),
                            cell_outlines: self.cell_outlines,
                            font_scale: self.font_scale,
                            tab_labels: self.tab_labels.clone(),
                        });
                    } else if !enabled {
                        self.synchronized = None;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn mouse_options(&self) -> MouseOptions {
        MouseOptions {
            tracking: if self.mouse_any_tracking { MouseTracking::Any }
                else if self.mouse_button_tracking { MouseTracking::Drag }
                else if self.mouse_normal_tracking { MouseTracking::Buttons }
                else { MouseTracking::Off },
            encoding: if self.mouse_sgr_encoding { MouseEncoding::Sgr }
                else if self.mouse_urxvt_encoding { MouseEncoding::Urxvt }
                else { MouseEncoding::Legacy },
        }
    }

    pub fn mouse_tracking_enabled(&self) -> bool {
        self.mouse_normal_tracking || self.mouse_button_tracking || self.mouse_any_tracking
    }

    fn encode_mouse(&self, button_code: u8, release: bool, col: usize, row: usize) -> Vec<u8> {
        let col = col.min(self.cols - 1).saturating_add(1);
        let row = row.min(self.rows - 1).saturating_add(1);
        if self.mouse_sgr_encoding {
            return alloc::format!(
                "\x1b[<{};{};{}{}",
                button_code,
                col,
                row,
                if release { 'm' } else { 'M' }
            )
            .into_bytes();
        }
        if self.mouse_urxvt_encoding {
            let code = if release { 3 } else { button_code };
            return alloc::format!("\x1b[{};{};{}M", code.saturating_add(32), col, row)
                .into_bytes();
        }

        // The original X10 encoding has one byte per coordinate. This shell's
        // fixed grid is comfortably inside its 223-cell representable range.
        let code = if release { 3 } else { button_code };
        vec![
            0x1b,
            b'[',
            b'M',
            code.saturating_add(32),
            (col as u8).saturating_add(32),
            (row as u8).saturating_add(32),
        ]
    }

    fn move_cursor_vertical(&mut self, delta: isize) {
        self.cursor_row = self
            .cursor_row
            .saturating_add_signed(delta)
            .min(self.rows - 1);
        self.dirty = true;
    }

    fn move_cursor_horizontal(&mut self, delta: isize) {
        self.cursor_col = self
            .cursor_col
            .saturating_add_signed(delta)
            .min(self.cols - 1);
        self.dirty = true;
    }

    fn restore_cursor(&mut self) {
        self.cursor_col = self.saved_col.min(self.cols - 1);
        self.cursor_row = self.saved_row.min(self.rows - 1);
        self.pending_wrap = false;
        self.dirty = true;
    }

    fn carriage_return(&mut self) {
        self.cursor_col = 0;
        self.pending_wrap = false;
        self.dirty = true;
    }

    fn backspace(&mut self) {
        self.cursor_col = self.cursor_col.saturating_sub(1);
        self.pending_wrap = false;
        self.dirty = true;
    }

    fn horizontal_tab(&mut self) {
        let next = (self.cursor_col / TAB_WIDTH + 1).saturating_mul(TAB_WIDTH);
        self.cursor_col = next.min(self.cols - 1);
        self.pending_wrap = false;
        self.dirty = true;
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.cursor_row == self.scroll_bottom {
            self.shift_lines_up(self.scroll_top, self.scroll_bottom, 1);
        } else {
            self.cursor_row = self.cursor_row.saturating_add(1).min(self.rows - 1);
            self.dirty = true;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.cursor_row == self.scroll_top {
            self.shift_lines_down(self.scroll_top, self.scroll_bottom, 1);
        } else {
            self.cursor_row = self.cursor_row.saturating_sub(1);
            self.dirty = true;
        }
    }

    fn put_char(&mut self, ch: char) {
        // Match microfont's variable-width SPECIAL icons. Expand to internal half
        // glyphs so retained rendering, cursor movement and diffs stay in cells.
        let icon_cells: Option<&[char]> = match ch {
            '\u{2328}' => Some(&['\u{e000}', '\u{e001}']),
            '\u{1f5fa}' => Some(&['\u{e002}', '\u{e003}', '\u{e004}']),
            _ => None,
        };
        if let Some(cells) = icon_cells {
            for &cell in cells { self.put_char(cell); }
            return;
        }
        if ch == '🥁'
            && self.cols >= 2
            && let Some(cells) = emoji_cell::cells(ch)
        {
            // Start on the next row if the drum cannot fit on this one.
            if self.cursor_col == self.cols - 1 {
                self.pending_wrap = true;
            }
            for cell in cells {
                self.put_char(cell);
            }
            return;
        }

        if self.pending_wrap {
            self.cursor_col = 0;
            self.line_feed();
        }

        let index = self.cursor_row * self.cols + self.cursor_col;
        self.cells[index] = Cell {
            glyph: ch,
            style: self.current_style,
        };
        if self.cursor_col == self.cols - 1 {
            self.pending_wrap = true;
        } else {
            self.cursor_col += 1;
        }
        self.dirty = true;
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.clear_line_range(self.cursor_row, self.cursor_col, self.cols);
                for row in self.cursor_row + 1..self.rows {
                    self.clear_line_range(row, 0, self.cols);
                }
            }
            1 => {
                for row in 0..self.cursor_row {
                    self.clear_line_range(row, 0, self.cols);
                }
                self.clear_line_range(self.cursor_row, 0, self.cursor_col + 1);
            }
            2 | 3 => self.clear_all(),
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: usize) {
        match mode {
            0 => self.clear_line_range(self.cursor_row, self.cursor_col, self.cols),
            1 => self.clear_line_range(self.cursor_row, 0, self.cursor_col + 1),
            2 => self.clear_line_range(self.cursor_row, 0, self.cols),
            _ => {}
        }
    }

    fn insert_chars(&mut self, count: usize) {
        let count = count.max(1).min(self.cols - self.cursor_col);
        let start = self.cursor_row * self.cols + self.cursor_col;
        let end = (self.cursor_row + 1) * self.cols;
        // Move complete cells, including their styling, and discard only the
        // cells that pass the right edge of this row.
        self.cells.copy_within(start..end - count, start + count);
        self.clear_line_range(self.cursor_row, self.cursor_col, self.cursor_col + count);
    }

    fn delete_chars(&mut self, count: usize) {
        let count = count.max(1).min(self.cols - self.cursor_col);
        let start = self.cursor_row * self.cols + self.cursor_col;
        let end = (self.cursor_row + 1) * self.cols;
        self.cells.copy_within(start + count..end, start);
        self.clear_line_range(self.cursor_row, self.cols - count, self.cols);
    }

    fn erase_chars(&mut self, count: usize) {
        let count = count.max(1).min(self.cols - self.cursor_col);
        self.clear_line_range(self.cursor_row, self.cursor_col, self.cursor_col + count);
    }

    fn clear_all(&mut self) {
        let blank = self.erase_blank();
        self.cells.fill(blank);
        self.dirty = true;
    }

    fn clear_line_range(&mut self, row: usize, start: usize, end: usize) {
        if row >= self.rows {
            return;
        }
        let start = start.min(self.cols);
        let end = end.min(self.cols);
        if start >= end {
            return;
        }
        let line_start = row * self.cols;
        let blank = self.erase_blank();
        self.cells[line_start + start..line_start + end].fill(blank);
        self.dirty = true;
    }

    fn erase_blank(&self) -> Cell {
        Cell {
            glyph: ' ',
            style: CellStyle {
                foreground: TerminalColor::Default,
                background: self.current_style.background,
                bold: false,
                underline: false,
                reversed: false,
            },
        }
    }

    fn insert_lines(&mut self, count: usize) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        self.shift_lines_down(self.cursor_row, self.scroll_bottom, count);
    }

    fn delete_lines(&mut self, count: usize) {
        if self.cursor_row < self.scroll_top || self.cursor_row > self.scroll_bottom {
            return;
        }
        self.shift_lines_up(self.cursor_row, self.scroll_bottom, count);
    }

    fn shift_lines_up(&mut self, top: usize, bottom: usize, count: usize) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let height = bottom - top + 1;
        let count = count.max(1).min(height);
        if count < height {
            let source_start = (top + count) * self.cols;
            let source_end = (bottom + 1) * self.cols;
            let destination = top * self.cols;
            self.cells
                .copy_within(source_start..source_end, destination);
        }
        for row in bottom + 1 - count..=bottom {
            self.clear_line_range(row, 0, self.cols);
        }
        self.dirty = true;
    }

    fn shift_lines_down(&mut self, top: usize, bottom: usize, count: usize) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let height = bottom - top + 1;
        let count = count.max(1).min(height);
        if count < height {
            let source_start = top * self.cols;
            let source_end = (bottom + 1 - count) * self.cols;
            let destination = (top + count) * self.cols;
            self.cells
                .copy_within(source_start..source_end, destination);
        }
        for row in top..top + count {
            self.clear_line_range(row, 0, self.cols);
        }
        self.dirty = true;
    }

    fn set_scroll_region(&mut self, params: &[usize]) {
        let top = position_param(params, 0);
        let bottom = match params.get(1).copied().unwrap_or(0) {
            0 => self.rows,
            value => value,
        };
        if top <= bottom && bottom <= self.rows {
            self.scroll_top = top - 1;
            self.scroll_bottom = bottom - 1;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
        }
        self.cursor_col = 0;
        self.cursor_row = 0;
        self.pending_wrap = false;
        self.dirty = true;
    }
}

fn parse_csi_params(raw: &[u8]) -> Option<(bool, Vec<usize>)> {
    let private = raw.first() == Some(&b'?');
    let raw = if private { &raw[1..] } else { raw };
    if raw.is_empty() {
        return Some((private, Vec::new()));
    }

    let mut params = Vec::new();
    for field in raw.split(|byte| *byte == b';') {
        let mut value = 0usize;
        for &byte in field {
            if !byte.is_ascii_digit() {
                // Unsupported parameter prefixes (>, <, =) and intermediate
                // or colon bytes must not turn into zero-valued ANSI commands.
                return None;
            }
            value = value
                .saturating_mul(10)
                .saturating_add((byte - b'0') as usize);
        }
        params.push(value);
    }
    Some((private, params))
}

fn count_param(params: &[usize]) -> usize {
    params.first().copied().unwrap_or(1).max(1)
}

fn cursor_count(params: &[usize]) -> isize {
    count_param(params).min(isize::MAX as usize) as isize
}

fn position_param(params: &[usize], index: usize) -> usize {
    params.get(index).copied().unwrap_or(1).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_icons_reserve_their_styled_cells_and_can_be_overwritten() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed("\x1b[47m⌨🗺X".as_bytes());
        assert_eq!(terminal.cursor().col, 6);
        let cells = terminal.cells();
        assert_eq!(cells[..6].iter().map(|cell| cell.glyph).collect::<String>(),
            "\u{e000}\u{e001}\u{e002}\u{e003}\u{e004}X");
        assert!(cells[..5].iter().all(|cell| cell.style == cells[5].style));
        terminal.feed(b"\x1b[1;1Habcdef");
        assert_eq!(rows(&terminal)[0], "abcdef  ");
    }

    fn rows(terminal: &Terminal) -> Vec<String> {
        terminal.render_rows()
    }

    #[test]
    fn wraps_and_scrolls_at_the_bottom_margin() {
        let mut terminal = Terminal::new(4, 2);
        terminal.feed(b"abcdEFGHx");

        assert_eq!(rows(&terminal), ["EFGH", "x   "]);
        assert_eq!(
            terminal.cursor(),
            Cursor {
                col: 1,
                row: 1,
                visible: true
            }
        );
    }

    #[test]
    fn keeps_utf8_and_csi_state_across_chunks() {
        let mut terminal = Terminal::new(8, 2);
        terminal.feed(&[0xe2]);
        terminal.feed(&[0x98]);
        terminal.feed(&[0x83]);
        terminal.feed(b"abc\x1b[2;");
        terminal.feed(b"3HZ");

        assert_eq!(rows(&terminal), ["\u{2603}abc    ", "  Z     "]);
    }

    #[test]
    fn drum_emoji_occupies_two_editor_columns() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed("\x1b[47m~🥁:x".as_bytes());
        assert_eq!(rows(&terminal), ["~🥁 :x   "]);
        let cells = terminal.cells();
        assert_eq!(emoji_cell::decode(cells[1].glyph), Some(('🥁', 0)));
        assert_eq!(emoji_cell::decode(cells[2].glyph), Some(('🥁', 1)));
        assert_eq!(cells[1].style, cells[0].style);
        assert_eq!(cells[2].style, cells[0].style);
        assert_eq!(terminal.cursor().col, 5);
    }

    #[test]
    fn drum_emoji_wraps_as_one_glyph() {
        let mut terminal = Terminal::new(4, 2);
        terminal.feed("abc🥁x".as_bytes());
        assert_eq!(rows(&terminal), ["abc ", "🥁 x "]);
        assert_eq!(terminal.cursor().col, 3);
        assert_eq!(terminal.cursor().row, 1);
    }

    #[test]
    fn drum_emoji_falls_back_to_its_scalar_on_a_one_column_screen() {
        let mut terminal = Terminal::new(1, 2);
        terminal.feed("🥁x".as_bytes());
        assert_eq!(rows(&terminal), ["🥁", "x"]);
        assert_eq!(terminal.cells()[0].glyph, '🥁');
    }

    #[test]
    fn malformed_utf8_does_not_consume_following_ascii() {
        let mut terminal = Terminal::new(4, 1);
        terminal.feed(&[0xe2, b'X']);

        assert_eq!(rows(&terminal), ["\u{fffd}X  "]);
    }

    #[test]
    fn erases_ranges_without_changing_text_behavior_for_sgr() {
        let mut terminal = Terminal::new(6, 2);
        terminal.feed(b"abcdef\r\n123456\x1b[1;3H\x1b[31m\x1b[K");

        assert_eq!(rows(&terminal), ["ab    ", "123456"]);
    }

    #[test]
    fn raw_character_editing_specimen_survives_every_chunk_boundary() {
        let specimen = b"ABCDEFGHIJ\r\nABCDEFGHIJ\r\nABCDEFGHIJ\x1b[1;3H\x1b[2@\x1b[2;3H\x1b[2P\x1b[3;3H\x1b[2X";
        for split in 0..=specimen.len() {
            let mut terminal = Terminal::new(10, 3);
            terminal.feed(&specimen[..split]);
            terminal.feed(&specimen[split..]);

            assert_eq!(rows(&terminal), ["AB  CDEFGH", "ABEFGHIJ  ", "AB  EFGHIJ"]);
            assert_eq!(terminal.cursor(), Cursor { col: 2, row: 2, visible: true });
        }
    }

    #[test]
    fn character_editing_defaults_zero_and_omitted_counts_to_one() {
        for (command, expected) in [
            (b'@', "ab cdefghi"),
            (b'P', "abdefghij "),
            (b'X', "ab defghij"),
        ] {
            for prefix in [b"\x1b[".as_slice(), b"\x1b[0"] {
                let mut terminal = Terminal::new(10, 1);
                terminal.feed(b"abcdefghij\x1b[1;3H");
                terminal.take_dirty();
                let cursor = terminal.cursor();
                terminal.feed(prefix);
                terminal.feed(&[command]);

                assert_eq!(rows(&terminal), [expected]);
                assert_eq!(terminal.cursor(), cursor);
                assert!(terminal.take_dirty());
            }
        }
    }

    #[test]
    fn character_editing_clamps_huge_counts_to_the_current_row() {
        for command in [b'@', b'P', b'X'] {
            let mut terminal = Terminal::new(10, 3);
            terminal.feed(b"ABCDEFGHIJ\r\nabcdefghij\r\n0123456789\x1b[2;6H");
            let cursor = terminal.cursor();
            terminal.feed(b"\x1b[999999999999999999999999999999999999999999999999999999999999");
            terminal.feed(&[command]);

            assert_eq!(rows(&terminal), ["ABCDEFGHIJ", "abcde     ", "0123456789"]);
            assert_eq!(terminal.cursor(), cursor);
        }
    }

    #[test]
    fn character_editing_moves_styles_and_uses_background_only_for_blanks() {
        for command in [b'@', b'P', b'X'] {
            let mut terminal = Terminal::new(8, 1);
            terminal.feed(b"\x1b[31mAB\x1b[32;4mCD\x1b[33;7mEF\x1b[34mGH\x1b[35;44;4;7m\x1b[1;3H");
            let before = terminal.cells().to_vec();
            terminal.feed(&[0x1b, b'[', b'2', command]);
            let cells = terminal.cells();
            assert_eq!(&cells[..2], &before[..2]);
            let blanks = match command {
                b'@' => {
                    assert_eq!(&cells[4..], &before[2..6]);
                    &cells[2..4]
                }
                b'P' => {
                    assert_eq!(&cells[2..6], &before[4..]);
                    &cells[6..]
                }
                _ => {
                    assert_eq!(&cells[4..], &before[4..]);
                    &cells[2..4]
                }
            };
            assert!(blanks.iter().all(|cell| *cell == Cell {
                glyph: ' ',
                style: CellStyle { background: TerminalColor::Indexed(4), ..CellStyle::default() },
            }));

            terminal.feed(b"Z");
            assert_eq!(terminal.cells()[2], Cell {
                glyph: 'Z',
                style: CellStyle {
                    foreground: TerminalColor::Indexed(5),
                    background: TerminalColor::Indexed(4),
                    bold: false,
                    underline: true,
                    reversed: true,
                },
            });
        }
    }

    #[test]
    fn character_editing_cancels_pending_wrap_without_overwriting_saved_cursor() {
        for command in [b'@', b'P', b'X'] {
            let mut terminal = Terminal::new(4, 2);
            terminal.feed(b"\x1b[2;2H\x1b[s\x1b[Habcd");
            terminal.feed(&[0x1b, b'[', command]);
            assert_eq!(terminal.cursor(), Cursor { col: 3, row: 0, visible: true });
            terminal.feed(b"Z");
            assert_eq!(rows(&terminal), ["abcZ", "    "]);
            terminal.feed(b"Y\x1b[u");
            assert_eq!(rows(&terminal), ["abcZ", "Y   "]);
            assert_eq!(terminal.cursor(), Cursor { col: 1, row: 1, visible: true });
        }
    }

    #[test]
    fn character_editing_keeps_the_existing_unicode_scalar_cell_model() {
        for (command, expected) in [
            (b'@', "a 界e\u{301}λ"),
            (b'P', "ae\u{301}λz "),
            (b'X', "a e\u{301}λz"),
        ] {
            let mut terminal = Terminal::new(6, 1);
            terminal.feed("a界e\u{301}λz\x1b[1;2H".as_bytes());
            terminal.feed(&[0x1b, b'[', command]);
            assert_eq!(rows(&terminal), [expected]);
        }
    }

    #[test]
    fn private_and_intermediate_edit_commands_do_not_modify_cells_or_pending_wrap() {
        let mut terminal = Terminal::new(4, 2);
        terminal.feed(b"abcd");
        let cursor = terminal.cursor();
        terminal.take_dirty();
        for sequence in [b"\x1b[?2@".as_slice(), b"\x1b[2 @", b"\x1b[>2P", b"\x1b[2$X"] {
            terminal.feed(sequence);
            assert_eq!(rows(&terminal), ["abcd", "    "]);
            assert_eq!(terminal.cursor(), cursor);
            assert!(!terminal.take_dirty());
        }
        terminal.feed(b"Z");
        assert_eq!(rows(&terminal), ["abcd", "Z   "]);
    }

    #[test]
    fn records_standard_bright_indexed_and_truecolor_foregrounds() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed(b"\x1b[30mA\x1b[37mB\x1b[90mC\x1b[97mD\x1b[38;5;202mE\x1b[38;2;1;2;3mF");

        let cells = terminal.cells();
        assert_eq!(cells[0].style.foreground, TerminalColor::Indexed(0));
        assert_eq!(cells[1].style.foreground, TerminalColor::Indexed(7));
        assert_eq!(cells[2].style.foreground, TerminalColor::Indexed(8));
        assert_eq!(cells[3].style.foreground, TerminalColor::Indexed(15));
        assert_eq!(cells[4].style.foreground, TerminalColor::Indexed(202));
        assert_eq!(
            cells[5].style.foreground,
            TerminalColor::Rgb {
                red: 1,
                green: 2,
                blue: 3
            }
        );
    }

    #[test]
    fn resets_foreground_with_default_empty_and_full_reset_sgr() {
        let mut terminal = Terminal::new(6, 1);
        terminal.feed(b"\x1b[31mA\x1b[39mB\x1b[32m\x1b[mC\x1b[33m\x1b[0mD");

        assert_eq!(
            terminal.cells()[0].style.foreground,
            TerminalColor::Indexed(1)
        );
        for cell in &terminal.cells()[1..4] {
            assert_eq!(cell.style.foreground, TerminalColor::Default);
        }

    }

    #[test]
    fn records_and_resets_bold_independently() {
        let mut terminal = Terminal::new(4, 1);
        terminal.feed(b"\x1b[1mA\x1b[22mB\x1b[1mC\x1b[0mD");
        assert!(terminal.cells()[0].style.bold);
        assert!(!terminal.cells()[1].style.bold);
        assert!(terminal.cells()[2].style.bold);
        assert!(!terminal.cells()[3].style.bold);
    }

    #[test]
    fn records_standard_bright_indexed_and_truecolor_backgrounds() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed(b"\x1b[40mA\x1b[47mB\x1b[100mC\x1b[107mD\x1b[48;5;202mE\x1b[48;2;1;2;3mF");

        let cells = terminal.cells();
        assert_eq!(cells[0].style.background, TerminalColor::Indexed(0));
        assert_eq!(cells[1].style.background, TerminalColor::Indexed(7));
        assert_eq!(cells[2].style.background, TerminalColor::Indexed(8));
        assert_eq!(cells[3].style.background, TerminalColor::Indexed(15));
        assert_eq!(cells[4].style.background, TerminalColor::Indexed(202));
        assert_eq!(
            cells[5].style.background,
            TerminalColor::Rgb {
                red: 1,
                green: 2,
                blue: 3
            }
        );
    }

    #[test]
    fn resets_background_with_default_empty_and_full_reset_sgr() {
        let mut terminal = Terminal::new(6, 1);
        terminal.feed(b"\x1b[44mA\x1b[49mB\x1b[45m\x1b[mC\x1b[46m\x1b[0mD");

        assert_eq!(
            terminal.cells()[0].style.background,
            TerminalColor::Indexed(4)
        );
        for cell in &terminal.cells()[1..4] {
            assert_eq!(cell.style.background, TerminalColor::Default);
        }
    }

    #[test]
    fn records_reverse_video_until_its_own_or_full_reset() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed(b"\x1b[31;44;4;7mA\x1b[27mB\x1b[7mC\x1b[mD\x1b[7mE\x1b[0mF");

        let cells = terminal.cells();
        assert!(cells[0].style.reversed);
        assert!(!cells[1].style.reversed);
        assert_eq!(cells[0].style.foreground, TerminalColor::Indexed(1));
        assert_eq!(cells[0].style.background, TerminalColor::Indexed(4));
        assert_eq!(cells[0].style.foreground, cells[1].style.foreground);
        assert_eq!(cells[0].style.background, cells[1].style.background);
        assert!(cells[0].style.underline && cells[1].style.underline);
        assert!(cells[2].style.reversed);
        assert_eq!(cells[3].style, CellStyle::default());
        assert!(cells[4].style.reversed);
        assert_eq!(cells[5].style, CellStyle::default());
    }

    #[test]
    fn erased_reverse_video_cells_keep_background_without_inheriting_selection() {
        let mut terminal = Terminal::new(4, 1);
        terminal.feed(b"\x1b[31;44;7mAB\r\x1b[K");

        assert!(terminal.cells().iter().all(|cell| {
            cell.glyph == ' '
                && cell.style.background == TerminalColor::Indexed(4)
                && !cell.style.reversed
        }));
        terminal.feed(b"C");
        assert!(terminal.cells()[0].style.reversed);
    }

    #[test]
    fn erased_cells_keep_the_current_background() {
        let mut terminal = Terminal::new(6, 1);
        terminal.feed(b"abcdef\x1b[1G\x1b[48;2;9;8;7m\x1b[2K");

        for cell in terminal.cells() {
            assert_eq!(
                cell.style.background,
                TerminalColor::Rgb {
                    red: 9,
                    green: 8,
                    blue: 7
                }
            );
        }
    }

    #[test]
    fn inserts_and_deletes_lines_inside_scroll_region() {
        let mut terminal = Terminal::new(3, 4);
        terminal.feed(b"aaa\r\nbbb\r\nccc\r\nddd");
        terminal.feed(b"\x1b[2;4r\x1b[3;1H\x1b[L");
        assert_eq!(rows(&terminal), ["aaa", "bbb", "   ", "ccc"]);

        terminal.feed(b"\x1b[M");
        assert_eq!(rows(&terminal), ["aaa", "bbb", "ccc", "   "]);
    }

    #[test]
    fn ignores_osc_terminated_by_bel_or_split_st() {
        let mut terminal = Terminal::new(8, 1);
        terminal.feed(b"A\x1b]0;title\x07B\x1b]777;ignored\x1b");
        terminal.feed(b"\\C");

        assert_eq!(rows(&terminal), ["ABC     "]);
    }

    #[test]
    fn edit_life_commits_only_complete_reports_and_clears_on_exit() {
        let mut terminal = Terminal::new(8, 3);
        terminal.take_dirty();
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;7;9;0\x1b");
        assert!(terminal.edit_life().is_none());
        terminal.feed(b"\\");
        assert_eq!(terminal.edit_life().unwrap().scroll_revision, 7);
        assert!(terminal.take_dirty());
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;7;9;0\x07");
        assert!(!terminal.take_dirty(), "unchanged reports do not repaint");
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;8;10;0;garbage\x07");
        assert_eq!(terminal.edit_life().unwrap().scroll_revision, 7);
        assert!(!terminal.take_dirty());
        terminal.feed(b"\x1b[?1049l");
        assert!(terminal.edit_life().is_none());
        assert!(terminal.take_dirty());
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;8;10;0\x07");
        terminal.reset();
        assert!(terminal.edit_life().is_none());
    }

    #[test]
    fn edit_life_handles_byte_fragmentation_and_oversized_payloads() {
        let mut terminal = Terminal::new(8, 3);
        for byte in b"A\x1b]777;edit-life;1;1;0;1;8;1;0;1;1;2;1;3;1\x07B" {
            terminal.feed(core::slice::from_ref(byte));
        }
        assert_eq!(terminal.edit_life().unwrap().exclusions.len(), 1);
        assert_eq!(terminal.cells()[0].glyph, 'A');
        assert_eq!(terminal.cells()[1].glyph, 'B');
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;2;2;0");
        terminal.feed(&vec![b'0'; MAX_OSC_BYTES]);
        terminal.feed(b"\x07C");
        assert_eq!(terminal.edit_life().unwrap().emission_revision, 1);
        assert_eq!(terminal.cells()[2].glyph, 'C');
    }

    #[test]
    fn synchronized_frame_keeps_cells_cursor_and_mask_metadata_together() {
        let mut terminal = Terminal::new(8, 3);
        terminal.feed(b"A\x1b]777;edit-life;1;1;0;1;8;1;0;1;0\x07");
        terminal.take_dirty();
        let cursor = terminal.cursor();
        terminal.feed(b"\x1b[?2026h\x1b[1GB\x1b[2;3H");
        assert!(!terminal.is_dirty());
        assert!(!terminal.take_dirty());
        assert_eq!(terminal.cells()[0].glyph, 'A');
        assert_eq!(terminal.cursor(), cursor);
        assert_eq!(terminal.render_rows()[0], "A       ");
        terminal.feed(b"\x1b]777;edit-life;1;1;0;1;8;1;0;2;1;2;1;3;1\x07");
        assert_eq!(terminal.edit_life().unwrap().emission_revision, 1);
        // Even a close sequence split across separate guest vmcalls commits once.
        terminal.feed(b"\x1b[?2026");
        assert!(!terminal.is_dirty());
        terminal.feed(b"l");
        assert!(terminal.take_dirty());
        assert_eq!(terminal.cells()[0].glyph, 'B');
        assert_eq!(terminal.edit_life().unwrap().emission_revision, 2);
        assert_eq!(terminal.edit_life().unwrap().exclusions.len(), 1);
        assert_eq!(terminal.cursor().col, 2);
        terminal.feed(b"\x1b[?2026hC\x1b[?1049l");
        assert!(terminal.edit_life().is_none());
        assert!(terminal.take_dirty());
    }

    #[test]
    fn edit_life_v2_pause_and_resume_commit_with_their_terminal_frame() {
        let mut terminal = Terminal::new(8, 3);
        terminal.feed(b"\x1b[2;1Hpage\x1b]777;edit-life;2;1;1;0;1;8;1;7;9;0\x07");
        let active = terminal.edit_life().unwrap().clone();
        let page_cells = terminal.cells().to_vec();
        assert!(active.enabled && active.active);
        terminal.take_dirty();

        terminal.feed(b"\x1b[?2026h\x1b[1;1HFile\x1b]777;edit-life;2;1;0;0;1;8;1;7;9;0\x07");
        assert_eq!(terminal.cells(), page_cells);
        assert_eq!(terminal.edit_life(), Some(&active));
        assert!(!terminal.take_dirty(), "menu cells and pause stay hidden until the fence closes");
        terminal.feed(b"\x1b[?2026");
        assert_eq!(terminal.edit_life(), Some(&active));
        terminal.feed(b"l");
        assert!(terminal.take_dirty());
        assert_eq!(rows(&terminal), ["File    ", "page    ", "        "]);
        let mut paused = active.clone();
        paused.active = false;
        assert_eq!(terminal.edit_life(), Some(&paused), "pausing changes neither the toggle nor page revisions");

        // Ordinary terminal drawing removes the menu while the effect remains
        // paused. Page focus can then resume through metadata alone.
        terminal.feed(b"\x1b[?2026h\x1b[1;1H\x1b[2K\x1b[?2026l");
        assert!(terminal.take_dirty());
        assert_eq!(terminal.cells(), page_cells);
        assert_eq!(terminal.edit_life(), Some(&paused));
        terminal.feed(b"\x1b[?2026h\x1b]777;edit-life;2;1;1;0;1;8;1;7;9;0\x07");
        assert_eq!(terminal.edit_life(), Some(&paused));
        assert_eq!(terminal.cells(), page_cells);
        assert!(!terminal.take_dirty());
        terminal.feed(b"\x1b[?2026l");
        assert!(terminal.take_dirty(), "a metadata-only resume still publishes once");
        assert_eq!(terminal.edit_life(), Some(&active));
        assert_eq!(terminal.cells(), page_cells);
        assert!(!terminal.take_dirty());
    }

    #[test]
    fn font_scale_commits_complete_reports_and_ignores_malformed_updates() {
        let mut terminal = Terminal::new(8, 3);
        terminal.take_dirty();
        for byte in b"A\x1b]777;font-scale;1;3\x1b" {
            terminal.feed(core::slice::from_ref(byte));
        }
        assert_eq!(terminal.font_scale(), None, "unterminated metadata must remain private");
        terminal.feed(b"\\B");
        assert_eq!(terminal.font_scale(), Some(3));
        assert_eq!(terminal.cells()[0].glyph, 'A');
        assert_eq!(terminal.cells()[1].glyph, 'B');
        assert!(terminal.take_dirty());
        terminal.feed(b"\x1b]777;font-scale;1;3\x07");
        assert!(!terminal.take_dirty(), "unchanged metadata does not redraw");
        for report in [
            "\x1b]777;font-scale;1;0\x07", "\x1b]777;font-scale;1;9\x07",
            "\x1b]777;font-scale;1;3;\x07", "\x1b]777;font-scale;2;8\x07",
        ] {
            terminal.feed(report.as_bytes());
            assert_eq!(terminal.font_scale(), Some(3));
            assert!(!terminal.take_dirty());
        }
        terminal.feed(b"\x1b]777;font-scale;1;8");
        terminal.feed(&vec![b'0'; MAX_OSC_BYTES]);
        terminal.feed(b"\x07C");
        assert_eq!(terminal.font_scale(), Some(3));
        assert_eq!(terminal.cells()[2].glyph, 'C');
    }

    #[test]
    fn font_scale_and_cells_commit_in_one_synchronized_frame() {
        let mut terminal = Terminal::new(8, 3);
        terminal.feed(b"A\x1b]777;font-scale;1;2\x07");
        terminal.take_dirty();
        terminal.feed(b"\x1b[?2026h\x1b[1GB\x1b]777;font-scale;1;8\x07");
        assert_eq!(terminal.font_scale(), Some(2));
        assert_eq!(terminal.cells()[0].glyph, 'A');
        assert!(!terminal.take_dirty());
        terminal.feed(b"\x1b[?2026");
        assert_eq!(terminal.font_scale(), Some(2));
        terminal.feed(b"l");
        assert_eq!(terminal.font_scale(), Some(8));
        assert_eq!(terminal.cells()[0].glyph, 'B');
        assert!(terminal.take_dirty());
        assert!(!terminal.take_dirty());
    }

    #[test]
    fn font_scale_survives_resize_but_clears_with_terminal_ownership() {
        let mut terminal = Terminal::new(8, 3);
        terminal.feed(b"\x1b]777;font-scale;1;1\x07");
        terminal.resize(4, 2);
        assert_eq!(terminal.font_scale(), Some(1), "resize must not oscillate back to the default scale");
        terminal.reset();
        assert_eq!(terminal.font_scale(), None, "a newly claimed terminal starts at its host default");
        for mode in [47, 1047, 1049] {
            terminal.feed(b"\x1b]777;font-scale;1;7\x07");
            terminal.take_dirty();
            terminal.feed(alloc::format!("\x1b[?{mode}l").as_bytes());
            assert_eq!(terminal.font_scale(), None);
            assert!(terminal.take_dirty());
        }
        terminal.feed(b"\x1b]777;font-scale;1;4\x07\x1bc");
        assert_eq!(terminal.font_scale(), None);
    }

    #[test]
    fn tracks_cursor_visibility_save_and_restore() {
        let mut terminal = Terminal::new(5, 2);
        terminal.feed(b"ab\x1b[s\x1b[2;5H\x1b[?25lX\x1b[u");

        assert_eq!(
            terminal.cursor(),
            Cursor {
                col: 2,
                row: 0,
                visible: false
            }
        );
        terminal.feed(b"\x1b[?25h");
        assert!(terminal.cursor().visible);
    }

    #[test]
    fn resize_preserves_the_overlapping_cells() {
        let mut terminal = Terminal::new(4, 2);
        terminal.feed(b"ab\r\ncd");
        assert!(terminal.take_dirty());
        assert!(!terminal.is_dirty());

        terminal.resize(3, 3);
        assert_eq!(terminal.dimensions(), (3, 3));
        assert_eq!(rows(&terminal), ["ab ", "cd ", "   "]);
        assert!(terminal.take_dirty());

        terminal.reset();
        assert_eq!(rows(&terminal), ["   ", "   ", "   "]);
    }

    #[test]
    fn answers_cursor_and_device_attribute_queries() {
        let mut terminal = Terminal::new(8, 2);
        terminal.feed("\r…\x1b[6n\x1b[c".as_bytes());

        assert_eq!(terminal.take_responses(), b"\x1b[1;2R\x1b[?1;2c");
        assert!(terminal.take_responses().is_empty());
    }

    #[test]
    fn unsupported_keyboard_protocol_queries_and_modes_do_not_restore_cursor() {
        let mut terminal = Terminal::new(20, 4);
        terminal.feed(b"saved\x1b[s\x1b[3;8H");
        let cursor = terminal.cursor();
        let cells = terminal.cells().to_vec();
        terminal.take_dirty();

        for sequence in [b"\x1b[?u".as_slice(), b"\x1b[>1u", b"\x1b[<u", b"\x1b[=1u"] {
            terminal.feed(sequence);
            assert_eq!(terminal.cursor(), cursor);
            assert_eq!(terminal.cells(), cells);
            assert!(terminal.take_responses().is_empty());
            assert!(!terminal.is_dirty());
        }

        terminal.feed(b"\x1b[u");
        assert_eq!(terminal.cursor().col, 5);
        assert_eq!(terminal.cursor().row, 0);
    }

    #[test]
    fn secondary_device_attributes_query_does_not_return_primary_identity() {
        let mut terminal = Terminal::new(8, 2);
        terminal.feed(b"\x1b[>0c");
        assert!(terminal.take_responses().is_empty());
        terminal.feed(b"\x1b[c");
        assert_eq!(terminal.take_responses(), b"\x1b[?1;2c");
    }

    #[test]
    fn unsupported_sgr_subparameters_do_not_reset_current_colors() {
        let mut terminal = Terminal::new(2, 1);
        terminal.feed(b"\x1b[31m\x1b[4:2mA");
        assert_eq!(terminal.cells()[0].style.foreground, TerminalColor::Indexed(1));
    }

    #[test]
    fn reports_sgr_mouse_only_when_the_application_requests_it() {
        let mut terminal = Terminal::new(100, 27);
        assert_eq!(terminal.mouse_button(MouseButton::Left, true, 4, 2), None);

        terminal.feed(b"\x1b[?1000h\x1b[?1002h\x1b[?1015h\x1b[?1006h");
        assert_eq!(
            terminal.mouse_button(MouseButton::Left, true, 4, 2),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            terminal.mouse_button(MouseButton::Right, false, 4, 2),
            Some(b"\x1b[<2;5;3m".to_vec())
        );
        assert_eq!(
            terminal.mouse_motion(Some(MouseButton::Middle), 4, 2),
            Some(b"\x1b[<33;5;3M".to_vec())
        );
        assert_eq!(
            terminal.mouse_wheel(true, 4, 2),
            Some(b"\x1b[<64;5;3M".to_vec())
        );

        terminal.feed(b"\x1b[?1006l\x1b[?1015l\x1b[?1002l\x1b[?1000l");
        assert_eq!(terminal.mouse_button(MouseButton::Left, true, 4, 2), None);
    }

    #[test]
    fn cell_outlines_follow_the_committed_screen_and_clear_on_exit_or_resize() {
        let mut terminal = Terminal::new(10, 5);
        terminal.feed(b"\x1b[?1049h\x1b[?2026hA\x1b]777;cell-outlines;");
        terminal.feed(b"1;1;6;2;4;1\x07");
        assert_eq!(terminal.cells()[0].glyph, ' ');
        assert!(terminal.cell_outlines().as_slice().is_empty());
        assert!(!terminal.take_dirty());

        terminal.feed(b"\x1b[?2026l");
        assert_eq!(terminal.cells()[0].glyph, 'A');
        assert_eq!(terminal.cell_outlines().as_slice(), &[cell_outlines::CellRect {
            column: 6, row: 2, width: 4, height: 1,
        }]);
        assert!(terminal.take_dirty());

        terminal.feed(b"\x1b]777;cell-outlines;1;1;6;2;5;1\x07");
        assert_eq!(terminal.cell_outlines().as_slice().len(), 1);
        assert!(!terminal.take_dirty(), "invalid metadata must not redraw");
        terminal.resize(8, 4);
        assert!(terminal.cell_outlines().as_slice().is_empty());

        terminal.feed(b"\x1b]777;cell-outlines;1;1;2;2;4;1\x07");
        assert_eq!(terminal.cell_outlines().as_slice().len(), 1);
        terminal.feed(b"\x1b[?1049l");
        assert!(terminal.cell_outlines().as_slice().is_empty());
    }

    #[test]
    fn any_motion_and_button_motion_modes_remain_distinct() {
        let mut terminal = Terminal::new(8, 4);
        terminal.feed(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(terminal.mouse_motion(None, 1, 1), None);
        assert!(
            terminal
                .mouse_motion(Some(MouseButton::Left), 1, 1)
                .is_some()
        );

        terminal.feed(b"\x1b[?1003h");
        assert_eq!(
            terminal.mouse_motion(None, 1, 1),
            Some(b"\x1b[<35;2;2M".to_vec())
        );
    }
}
