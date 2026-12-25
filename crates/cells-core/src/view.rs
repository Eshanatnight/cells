//! The sheet, the cursor, and every transition between one view and the next.
//!
//! Each transition takes the state by value and returns the next one, so the
//! event loop is a fold over events rather than a pile of mutations.

use std::cmp::Reverse;

use crate::edit::{CellEdit, Edits};
use crate::model::Model;
use crate::section::Section;
use crate::types::{
    CellAddress, CellType, classify_cell, contains_fold, decimal_places, parse_address,
    parse_number,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptKind {
    #[default]
    None,
    Goto,
    Search,
    Command,
}

pub const MIN_COLUMN_WIDTH: usize = 3;
pub const MAX_COLUMN_WIDTH: usize = 32;
/// No single column may take more than this share of the grid.
///
/// Without it one fat column, such as a 48-character source path, pushes every
/// other column off the screen and hides the numbers the reader came for.
pub const COLUMN_WIDTH_SHARE: usize = 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selection {
    /// Document row, so the gutter number is the record number.
    pub row: usize,
    pub col: usize,
    /// The fixed corner of a selected block. Absent means the selection is the
    /// one cell under the cursor.
    pub anchor: Option<CellAddress>,
    /// `v` holds the anchor open, so ordinary movement extends the block
    /// instead of dropping it. Shift-movement extends without it.
    pub sticky: bool,
    pub row_scroll: usize,
    pub col_scroll: usize,
}

/// The selected block, normalised.
///
/// So it reads the same whichever corner the anchor happens to be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellRange {
    pub first_row: usize,
    pub last_row: usize,
    pub first_col: usize,
    pub last_col: usize,
}

impl CellRange {
    pub const fn contains(&self, row: usize, col: usize) -> bool {
        row >= self.first_row
            && row <= self.last_row
            && col >= self.first_col
            && col <= self.last_col
    }

    pub const fn cell_count(&self) -> usize {
        (self.last_row - self.first_row + 1) * (self.last_col - self.first_col + 1)
    }
}

impl Selection {
    pub fn selected_range(&self) -> CellRange {
        let anchor_row = self.anchor.map_or(self.row, |at| at.row);
        let anchor_col = self.anchor.map_or(self.col, |at| at.col);
        CellRange {
            first_row: self.row.min(anchor_row),
            last_row: self.row.max(anchor_row),
            first_col: self.col.min(anchor_col),
            last_col: self.col.max(anchor_col),
        }
    }

    /// True when the selection covers more than the cursor's own cell.
    ///
    /// Which is what makes the status bar switch from showing a value to
    /// showing totals.
    pub fn has_range(&self) -> bool {
        self.anchor.is_some_and(|at| at.row != self.row || at.col != self.col)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toggles {
    pub heatmap: bool,
    pub help: bool,
}

impl Default for Toggles {
    fn default() -> Self {
        Self { heatmap: true, help: false }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    pub kind: PromptKind,
    pub input: CellInput,
    /// Transient feedback such as "no match".
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    /// Data lines that fit on screen.
    pub data_rows: i32,
    /// Columns available to cells, gutter excluded.
    pub grid_width: i32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self { data_rows: 20, grid_width: 80 }
    }
}

/// A single-line editable buffer with a byte-offset caret on a UTF-8 boundary.
///
/// Shared by cell insert mode and the command/search/goto prompt line so both
/// get identical character- and word-editing behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CellInput {
    pub text: String,
    pub caret: usize,
}

impl CellInput {
    pub const fn from_text(text: String) -> Self {
        let caret = text.len();
        Self { text, caret }
    }

    pub fn insert_text(self, text: &str) -> Self {
        let at = self.caret.min(self.text.len());
        let head = self.text.get(..at).unwrap_or_default();
        let tail = self.text.get(at..).unwrap_or_default();
        Self { text: format!("{head}{text}{tail}"), caret: at + text.len() }
    }

    pub fn delete_back(self) -> Self {
        if self.caret == 0 {
            return self;
        }
        let from = prev_boundary(&self.text, self.caret);
        let head = self.text.get(..from).unwrap_or_default();
        let tail = self.text.get(self.caret..).unwrap_or_default();
        Self { text: format!("{head}{tail}"), caret: from }
    }

    pub fn delete_forward(self) -> Self {
        if self.caret >= self.text.len() {
            return self;
        }
        let to = next_boundary(&self.text, self.caret);
        let head = self.text.get(..self.caret).unwrap_or_default();
        let tail = self.text.get(to..).unwrap_or_default();
        Self { text: format!("{head}{tail}"), caret: self.caret }
    }

    pub fn move_caret(self, direction: i32) -> Self {
        let caret = if direction >= 0 {
            next_boundary(&self.text, self.caret)
        } else {
            prev_boundary(&self.text, self.caret)
        };
        Self { caret, ..self }
    }

    pub fn caret_to_edge(self, direction: i32) -> Self {
        let caret = if direction >= 0 { self.text.len() } else { 0 };
        Self { caret, ..self }
    }

    pub fn delete_word_back(self) -> Self {
        let bytes = self.text.as_bytes();
        let mut at = self.caret.min(self.text.len());
        // A continuation byte is never a space, so stepping back over bytes can
        // only stop on a boundary.
        while at > 0 && bytes.get(at - 1) == Some(&b' ') {
            at -= 1;
        }
        while at > 0 && bytes.get(at - 1).is_some_and(|&byte| byte != b' ') {
            at -= 1;
        }
        let head = self.text.get(..at).unwrap_or_default();
        let tail = self.text.get(self.caret..).unwrap_or_default();
        Self { text: format!("{head}{tail}"), caret: at }
    }

    pub fn clear(self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewState {
    pub selection: Selection,
    pub toggles: Toggles,
    pub prompt: Prompt,
    pub viewport: Viewport,
    pub search: String,
    /// Insert mode is this being present. There is no mode enum and no mode
    /// machine: either a cell is being typed into, or it is not.
    pub input: Option<CellInput>,
}

impl ViewState {
    pub const fn inserting(&self) -> bool {
        self.input.is_some()
    }
}

/// Column widths are auto-fitted rather than resizable, so the fitting has to
/// be good: cap what a column may take, then hand the leftover space to
/// whichever columns are still cut off.
fn compute_column_widths(model: &Model, edits: &Edits, grid_width: i32) -> Vec<usize> {
    // What the file measured, widened by anything typed since. Measuring the
    // file again after every keystroke is the cost this whole design exists to
    // avoid, and a handful of typed cells is a handful to look at.
    let typed = edits.column_widths(model.column_width.len());
    let wanted: Vec<usize> = model
        .column_width
        .iter()
        .zip(&typed)
        .map(|(&measured, &typed)| measured.max(typed))
        .collect();
    let wanted = &wanted;
    let room = usize::try_from(grid_width.max(1)).unwrap_or(1);
    // Reserve 1 cell for each column's trailing rule so N columns capped at
    // `1 / COLUMN_WIDTH_SHARE` of the grid all fit without dropping the last.
    let share = (room / COLUMN_WIDTH_SHARE).saturating_sub(1).max(1);
    let tight = share.clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH);

    let fit = |cap: usize| -> (Vec<usize>, usize) {
        let widths: Vec<usize> =
            wanted.iter().map(|&want| want.clamp(MIN_COLUMN_WIDTH, cap)).collect();
        // Each column carries a trailing rule.
        let total = widths.iter().map(|width| width + 1).sum();
        (widths, total)
    };

    // Try the generous cap first. If everything already fits there is room to
    // spend; otherwise fall back to the proportional cap so no single column
    // can crowd out the rest.
    let (mut widths, total) = fit(MAX_COLUMN_WIDTH);
    let mut total = total;
    if total > room {
        (widths, total) = fit(tight);
    }

    // Give what is left to the most truncated column, one cell at a time, so a
    // long source line or path uses space that no other column needs.
    for _ in 0..room.saturating_sub(total) {
        let hungriest = (0..widths.len())
            .filter_map(|col| {
                let want = wanted.get(col).copied()?;
                let have = widths.get(col).copied()?;
                Some((col, want.checked_sub(have).filter(|&short| short > 0)?))
            })
            // Ties go to the leftmost column, which is what scanning in file
            // order gave before.
            .max_by_key(|&(col, deficit)| (deficit, Reverse(col)))
            .map(|(col, _)| col);
        let Some(col) = hungriest else { break };
        if let Some(width) = widths.get_mut(col) {
            *width += 1;
        }
    }
    widths
}

/// The sheet.
///
/// Every row of the document under one set of global column widths, which is
/// what makes a column letter mean the same thing from the first line to the
/// last. Cheap to build, so every function that inspects the grid takes one
/// instead of five arguments. It borrows the model it was measured from, which
/// is how the compiler makes you rebuild it after a commit rather than let it
/// drift.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid<'a> {
    pub model: &'a Model,
    /// What has been typed into this sheet, read through before the document.
    pub edits: &'a Edits,
    /// Column widths for this frame, sized to the viewport. Held here so the
    /// scroll clamp, the hit map and the renderer cannot disagree about the
    /// layout.
    pub widths: Vec<usize>,
}

impl<'a> Grid<'a> {
    pub fn new(model: &'a Model, edits: &'a Edits, state: &ViewState) -> Self {
        Self {
            model,
            edits,
            widths: compute_column_widths(model, edits, state.viewport.grid_width),
        }
    }

    pub const fn row_count(&self) -> usize {
        self.model.doc.row_count()
    }

    pub const fn column_count(&self) -> usize {
        self.model.doc.max_field_count
    }

    pub fn cell(&self, row: usize, col: usize) -> &'a str {
        self.edits.cell(&self.model.doc, row, col)
    }

    pub fn column_width(&self, col: usize) -> usize {
        self.widths.get(col).copied().unwrap_or(MIN_COLUMN_WIDTH)
    }

    /// How many columns immediately right of `col` are empty on this row.
    ///
    /// A cell too wide for its column runs on over them, the way a spreadsheet
    /// spills text over empty neighbours, which is the only reason a one-cell
    /// banner row is legible in a grid sized for the table underneath it.
    pub fn spill_columns(&self, row: usize, col: usize) -> usize {
        (col + 1..self.column_count())
            .take_while(|&next| self.cell(row, next).is_empty())
            .count()
    }

    /// Rightmost column that fits when drawing starts at `selection.col_scroll`.
    ///
    /// Shared by the scroll clamp and the renderer so both agree on the window.
    pub fn last_visible_column(&self, selection: &Selection, grid_width: i32) -> usize {
        let columns = self.column_count();
        if columns == 0 {
            return 0;
        }
        let start = selection.col_scroll.min(columns - 1);
        let mut budget = i64::from(grid_width);
        let mut last = start;
        for col in start..columns {
            let needed = i64::try_from(self.column_width(col) + 1).unwrap_or(i64::MAX);
            if budget < needed && col > start {
                break;
            }
            budget -= needed;
            last = col;
        }
        last
    }

    /// What a selected block adds up to.
    ///
    /// Cells that do not parse as numbers are skipped, so `count` is the
    /// numeric count and the average it feeds agrees with the sum beside it.
    /// Absent when nothing in the block was a number, which is worth saying
    /// rather than reporting five zeroes.
    pub fn measure_range(&self, range: &CellRange) -> Option<Totals> {
        let rows = self.row_count();
        let columns = self.column_count();
        if rows == 0 || columns == 0 {
            return None;
        }
        let last_row = range.last_row.min(rows - 1);
        let last_col = range.last_col.min(columns - 1);

        let mut running = Running::default();
        for row in range.first_row..=last_row {
            for col in range.first_col..=last_col {
                running = running.plus(self.cell(row, col));
            }
        }
        running.finished()
    }

    /// The run of rows the sheet can answer for without reading the file.
    ///
    /// All of a text document. For a sheet decoded a window at a time it is
    /// whatever is decoded, which is what an incremental search can look at
    /// between keystrokes; pressing Enter reads the file instead.
    pub fn resident_rows(&self) -> (usize, usize) {
        let last = self.row_count().saturating_sub(1);
        self.model.doc.columns().map_or((0, last), |columns| {
            (
                columns.window.first_row.min(last),
                columns.window.last_row().saturating_sub(1).min(last),
            )
        })
    }

    /// Position of a numeric cell within the range its column covers inside its
    /// own section, in `0..=1`.
    ///
    /// Scoped to the section because one column letter spans the whole file: a
    /// thread ID of 708524 sharing column B with a run of 0.01-second times
    /// would otherwise flatten every one of them to black. Absent when the cell
    /// is not numeric or its column has no spread to show.
    ///
    /// The range stays the one the file was measured at, so a value typed past
    /// either end lands at that end of the scale rather than redrawing it.
    /// Stretching the range to fit one typed number would darken every other
    /// cell in the column, which is a worse answer than a cell at full heat.
    pub fn heat_fraction(&self, row: usize, col: usize) -> Option<f64> {
        let section = self.model.section_for_row(row)?;
        let info = section.columns.get(col)?;
        if info.kind != CellType::Number {
            return None;
        }
        let (low, high) = (info.min_value?, info.max_value?);
        if high <= low {
            return None;
        }
        let value = parse_number(self.cell(row, col))?;
        Some(((value - low) / (high - low)).clamp(0.0, 1.0))
    }

    pub fn cell_matches_search(&self, row: usize, col: usize, needle: &str) -> bool {
        !needle.is_empty() && contains_fold(self.cell(row, col), needle)
    }
}

fn shift(value: usize, delta: i32, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    let last = i64::try_from(count - 1).unwrap_or(i64::MAX);
    let moved = i64::try_from(value).unwrap_or(0) + i64::from(delta);
    usize::try_from(moved.clamp(0, last)).unwrap_or(0)
}

/// The caret is a byte offset held on a codepoint boundary, so these step over
/// whole characters.
fn next_boundary(text: &str, caret: usize) -> usize {
    let at = caret.min(text.len());
    text.get(at..)
        .and_then(|rest| rest.chars().next())
        .map_or(text.len(), |character| at + character.len_utf8())
}

fn prev_boundary(text: &str, caret: usize) -> usize {
    let at = caret.min(text.len());
    text.get(..at)
        .and_then(|head| head.chars().next_back())
        .map_or(0, |character| at - character.len_utf8())
}

impl ViewState {
    pub fn clamp_selection(mut self, grid: &Grid<'_>) -> Self {
        let rows = grid.row_count();
        let columns = grid.column_count();
        self.selection.row = if rows == 0 { 0 } else { self.selection.row.min(rows - 1) };
        self.selection.col =
            if columns == 0 { 0 } else { self.selection.col.min(columns - 1) };
        if let Some(anchor) = self.selection.anchor.as_mut() {
            anchor.row = if rows == 0 { 0 } else { anchor.row.min(rows - 1) };
            anchor.col = if columns == 0 { 0 } else { anchor.col.min(columns - 1) };
        }

        let page = usize::try_from(self.viewport.data_rows.max(1)).unwrap_or(1);
        if rows <= page {
            self.selection.row_scroll = 0;
        } else {
            if self.selection.row < self.selection.row_scroll {
                self.selection.row_scroll = self.selection.row;
            } else if self.selection.row >= self.selection.row_scroll + page {
                self.selection.row_scroll = self.selection.row - page + 1;
            }
            self.selection.row_scroll = self.selection.row_scroll.min(rows - page);
        }

        if columns == 0 {
            self.selection.col_scroll = 0;
            return self;
        }
        self.selection.col_scroll = self.selection.col_scroll.min(columns - 1);
        if self.selection.col < self.selection.col_scroll {
            self.selection.col_scroll = self.selection.col;
        }
        for _ in 0..columns {
            let visible =
                grid.last_visible_column(&self.selection, self.viewport.grid_width);
            if self.selection.col <= visible
                || self.selection.col_scroll >= self.selection.col
            {
                break;
            }
            self.selection.col_scroll += 1;
        }
        // Pull hidden columns back into view when the viewport widens (or
        // after startup positioning ran against the default viewport width).
        while self.selection.col_scroll > 0 {
            let mut probe = self.selection;
            probe.col_scroll -= 1;
            if self.selection.col
                > grid.last_visible_column(&probe, self.viewport.grid_width)
            {
                break;
            }
            self.selection.col_scroll -= 1;
        }
        self
    }

    pub fn move_cursor(mut self, grid: &Grid<'_>, row_delta: i32, col_delta: i32) -> Self {
        self.selection.row = shift(self.selection.row, row_delta, grid.row_count());
        self.selection.col = shift(self.selection.col, col_delta, grid.column_count());
        self.clamp_selection(grid)
    }

    pub fn page_cursor(self, grid: &Grid<'_>, pages: i32) -> Self {
        let page = (self.viewport.data_rows - 1).max(1);
        self.move_cursor(grid, pages.saturating_mul(page), 0)
    }

    pub fn cursor_to_row_edge(mut self, grid: &Grid<'_>, direction: i32) -> Self {
        let columns = grid.column_count();
        self.selection.col =
            if direction < 0 || columns == 0 { 0 } else { columns - 1 };
        self.clamp_selection(grid)
    }

    pub fn cursor_to_grid_edge(mut self, grid: &Grid<'_>, direction: i32) -> Self {
        let rows = grid.row_count();
        let columns = grid.column_count();
        if direction < 0 {
            self.selection.row = 0;
            self.selection.col = 0;
        } else {
            self.selection.row = rows.saturating_sub(1);
            self.selection.col = columns.saturating_sub(1);
        }
        self.clamp_selection(grid)
    }

    pub fn set_cursor(mut self, grid: &Grid<'_>, row: usize, col: usize) -> Self {
        self.selection.row = row;
        self.selection.col = col;
        self.clamp_selection(grid)
    }

    /// The anchor rule, applied once after any cursor movement so it lives in
    /// exactly one place.
    ///
    /// Extending opens a block from wherever the cursor was; a plain move
    /// closes it unless `v` is holding it open.
    pub const fn anchor_after_move(mut self, before: &Selection, extend: bool) -> Self {
        if !extend && !self.selection.sticky {
            return self.clear_range();
        }
        if self.selection.anchor.is_none() {
            self.selection.anchor = Some(CellAddress { col: before.col, row: before.row });
        }
        self
    }

    /// Holds the anchor open at the cursor, so ordinary movement extends.
    pub const fn begin_visual(mut self) -> Self {
        self.selection.anchor =
            Some(CellAddress { col: self.selection.col, row: self.selection.row });
        self.selection.sticky = true;
        self
    }

    pub const fn clear_range(mut self) -> Self {
        self.selection.anchor = None;
        self.selection.sticky = false;
        self
    }

    /// The cursor takes the near corner and the anchor the far one, and the
    /// frame is moved to the top of the block.
    ///
    /// Without that the clamp would merely bring the cursor into view, parking
    /// it on the last visible line with everything it just selected hidden
    /// below. The columns are left to the clamp, which brings the cursor's own
    /// column into view without scrolling away the ones to its left that say
    /// what the numbers are.
    pub fn select_range(mut self, grid: &Grid<'_>, range: CellRange) -> Self {
        self.selection.anchor =
            Some(CellAddress { col: range.last_col, row: range.last_row });
        self.selection.sticky = false;
        self.selection.row_scroll = range.first_row;
        self.set_cursor(grid, range.first_row, range.first_col)
    }

    pub fn select_column(self, grid: &Grid<'_>, col: usize) -> Self {
        let rows = grid.row_count();
        if rows == 0 {
            return self;
        }
        self.select_range(
            grid,
            CellRange { first_row: 0, last_row: rows - 1, first_col: col, last_col: col },
        )
    }

    pub fn select_row(self, grid: &Grid<'_>, row: usize) -> Self {
        let columns = grid.column_count();
        if columns == 0 {
            return self;
        }
        self.select_range(
            grid,
            CellRange {
                first_row: row,
                last_row: row,
                first_col: 0,
                last_col: columns - 1,
            },
        )
    }

    pub fn select_all(self, grid: &Grid<'_>) -> Self {
        let rows = grid.row_count();
        let columns = grid.column_count();
        if rows == 0 || columns == 0 {
            return self;
        }
        self.select_range(
            grid,
            CellRange {
                first_row: 0,
                last_row: rows - 1,
                first_col: 0,
                last_col: columns - 1,
            },
        )
    }

    /// The cursor's column, bounded by the block it sits in.
    ///
    /// One keystroke for the question a report of stacked tables usually
    /// raises.
    pub fn select_column_in_section(mut self, grid: &Grid<'_>) -> Self {
        let Some(section) = grid.model.section_for_row(self.selection.row) else {
            self.prompt.message = Some("this row is between blocks".to_owned());
            return self;
        };
        let (first_row, last_row) = (section.first_row, section.last_row);
        let col = self.selection.col;
        self.prompt.message = None;
        self.select_range(grid, CellRange { first_row, last_row, first_col: col, last_col: col })
    }

    /// Extends to the far end of the run the cursor is in.
    ///
    /// For a cell holding something, the last cell of the same kind before the
    /// run breaks; for an empty one, the next cell that holds anything. Lands
    /// on the block boundaries this file format already has.
    pub fn extend_to_run_edge(
        self,
        grid: &Grid<'_>,
        row_delta: i32,
        col_delta: i32,
    ) -> Self {
        let rows = grid.row_count();
        let columns = grid.column_count();
        if rows == 0 || columns == 0 {
            return self;
        }
        let before = self.selection;
        let start = classify_cell(grid.cell(before.row, before.col));

        let inside = |row: i64, col: i64| -> bool {
            row >= 0
                && col >= 0
                && row < i64::try_from(rows).unwrap_or(i64::MAX)
                && col < i64::try_from(columns).unwrap_or(i64::MAX)
        };
        let kind = |row: i64, col: i64| -> CellType {
            classify_cell(grid.cell(
                usize::try_from(row).unwrap_or(0),
                usize::try_from(col).unwrap_or(0),
            ))
        };

        let mut row = i64::try_from(before.row).unwrap_or(0);
        let mut col = i64::try_from(before.col).unwrap_or(0);
        let (row_step, col_step) = (i64::from(row_delta), i64::from(col_delta));

        if start == CellType::Empty {
            while inside(row + row_step, col + col_step) {
                row += row_step;
                col += col_step;
                if kind(row, col) != CellType::Empty {
                    break;
                }
            }
        } else {
            while inside(row + row_step, col + col_step)
                && kind(row + row_step, col + col_step) == start
            {
                row += row_step;
                col += col_step;
            }
        }

        self.set_cursor(
            grid,
            usize::try_from(row).unwrap_or(0),
            usize::try_from(col).unwrap_or(0),
        )
        .anchor_after_move(&before, true)
    }

    /// Sections are landmarks rather than pages.
    ///
    /// Selecting one moves the cursor to its first row instead of swapping out
    /// what is on screen.
    pub fn select_section(mut self, grid: &Grid<'_>, index: usize) -> Self {
        let sections: &[Section] = &grid.model.sections;
        if sections.is_empty() {
            return self;
        }
        let first_row = sections
            .get(index.min(sections.len() - 1))
            .map_or(0, |section| section.first_row);
        self.prompt.message = None;
        self.clear_range().set_cursor(grid, first_row, 0)
    }

    /// Landing on the next boundary rather than stepping an index means a
    /// cursor resting on one of the blank rows between two sections still goes
    /// somewhere sensible in both directions.
    pub fn step_section(self, grid: &Grid<'_>, direction: i32) -> Self {
        let sections: &[Section] = &grid.model.sections;
        if sections.is_empty() {
            return self;
        }
        let here = self.selection.row;
        let index = if direction >= 0 {
            sections.iter().position(|section| section.first_row > here).unwrap_or(0)
        } else {
            sections
                .iter()
                .rposition(|section| section.first_row < here)
                .unwrap_or(sections.len() - 1)
        };
        self.select_section(grid, index)
    }

    /// Resolves an A1 address against the grid.
    ///
    /// Reports through `prompt.message` when the address is malformed or
    /// outside the sheet. A pair such as `E97:E171` selects that block rather
    /// than jumping to one cell.
    pub fn goto_address(mut self, grid: &Grid<'_>, address: &str) -> Self {
        let (head, tail) = match address.split_once(':') {
            Some((head, tail)) => (head, Some(tail)),
            None => (address, None),
        };
        let from = parse_address(head);
        let to = tail.map_or(from, parse_address);
        let (Some(from), Some(to)) = (from, to) else {
            self.prompt.message =
                Some("expected an address such as C4 or C4:E9".to_owned());
            return self;
        };

        let rows = grid.row_count();
        let columns = grid.column_count();
        let outside = |at: CellAddress| at.row >= rows || at.col >= columns;
        if outside(from) || outside(to) {
            self.prompt.message = Some(format!("{address} is outside the sheet"));
            return self;
        }

        self.prompt.message = None;
        if tail.is_none() {
            return self.clear_range().set_cursor(grid, from.row, from.col);
        }
        self.select_range(
            grid,
            CellRange {
                first_row: from.row.min(to.row),
                last_row: from.row.max(to.row),
                first_col: from.col.min(to.col),
                last_col: from.col.max(to.col),
            },
        )
    }

    /// Searches cell text for `self.search`, wrapping around.
    ///
    /// `direction` is +1 or -1; `include_current` starts at the cursor rather
    /// than after it, which is what incremental typing wants.
    /// Searches the rows the sheet is holding, in the order the grid reads
    /// them, wrapping at both ends.
    ///
    /// For a text document that is the whole file. For one decoded a window at
    /// a time it is the window, which is what keeps an incremental preview
    /// instant on a twelve-million-row sheet; Enter, `n` and `N` read the file
    /// rather than coming through here.
    pub fn find_match(
        mut self,
        grid: &Grid<'_>,
        direction: i32,
        include_current: bool,
    ) -> Self {
        if self.search.is_empty() {
            return self;
        }
        let columns = grid.column_count();
        let (top, bottom) = grid.resident_rows();
        if grid.row_count() == 0 || columns == 0 || top > bottom {
            self.prompt.message = Some("nothing to search".to_owned());
            return self;
        }
        let total = (bottom - top + 1) * columns;
        let from = self.selection.row.clamp(top, bottom);
        let start = (from - top) * columns + self.selection.col.min(columns - 1);
        let first = usize::from(!include_current);

        for step in (0..total).map(|k| (first + k) % total) {
            let offset = if direction >= 0 { step } else { (total - step) % total };
            let at = (start + offset) % total;
            let (row, col) = (top + at / columns, at % columns);
            if grid.cell_matches_search(row, col, &self.search) {
                self.prompt.message = None;
                return self.clear_range().set_cursor(grid, row, col);
            }
        }
        self.prompt.message = Some(format!("no match for \"{}\"", self.search));
        self
    }

    /// Typing into a cell.
    ///
    /// `keep_text` starts from what the cell already holds with the caret at
    /// the end, which is `i`; starting empty is `R`. Either way the selection
    /// is dropped, because a write acts on the cursor's own cell.
    pub fn begin_insert(self, grid: &Grid<'_>, keep_text: bool) -> Self {
        let mut state = self.clear_range();
        let text = if keep_text {
            grid.cell(state.selection.row, state.selection.col).to_owned()
        } else {
            String::new()
        };
        state.input = Some(CellInput { caret: text.len(), text });
        state
    }

    pub fn end_insert(mut self) -> Self {
        self.input = None;
        self
    }

    pub fn insert_text(mut self, text: &str) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.insert_text(text));
        }
        self
    }

    pub fn delete_back(mut self) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.delete_back());
        }
        self
    }

    pub fn delete_forward(mut self) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.delete_forward());
        }
        self
    }

    pub fn move_caret(mut self, direction: i32) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.move_caret(direction));
        }
        self
    }

    pub fn caret_to_edge(mut self, direction: i32) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.caret_to_edge(direction));
        }
        self
    }

    pub fn delete_word_back(mut self) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.delete_word_back());
        }
        self
    }

    pub fn clear_input(mut self) -> Self {
        if let Some(input) = self.input.take() {
            self.input = Some(input.clear());
        }
        self
    }

    /// What committing what is being typed would write.
    ///
    /// Empty when nothing is being typed, and empty when the text is what the
    /// cell already held, so an edit that changes nothing costs no history.
    pub fn pending_edits(&self, grid: &Grid<'_>) -> Vec<CellEdit> {
        let Some(input) = self.input.as_ref() else { return Vec::new() };
        let (row, col) = (self.selection.row, self.selection.col);
        if grid.cell(row, col) == input.text {
            return Vec::new();
        }
        vec![CellEdit { row, col, text: input.text.clone() }]
    }

    /// The cells `x` empties: the selected block, or the cursor's own cell.
    ///
    /// Cells that are already empty are left out, so clearing a block that is
    /// half blank is one change over the half that was not.
    pub fn clear_edits(&self, grid: &Grid<'_>) -> Vec<CellEdit> {
        let range = self.selection.selected_range();
        (range.first_row..=range.last_row)
            .flat_map(|row| (range.first_col..=range.last_col).map(move |col| (row, col)))
            .filter(|&(row, col)| !grid.cell(row, col).is_empty())
            .map(|(row, col)| CellEdit { row, col, text: String::new() })
            .collect()
    }
}

/// What a selected block adds up to, as a value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub count: usize,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    /// Widest scale seen, so the sum prints at it.
    pub decimals: usize,
}

impl Totals {
    pub fn average(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        #[allow(clippy::cast_precision_loss, reason = "a count large enough to lose precision cannot fit in a document")]
        let count = self.count as f64;
        self.sum / count
    }
}

/// A total being accumulated, one cell at a time.
///
/// Apart from [`Totals`] because the compensation term is bookkeeping rather
/// than something anyone is shown, and because a sheet that holds only a window
/// of its rows folds them in as they stream off the file. One arithmetic, both
/// ways of reaching the cells.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Running {
    totals: Totals,
    sum: f64,
    /// Compensated summation. Sixty four-place times from a hotspot report do
    /// not accumulate to their own total naively, and the correction keeps the
    /// error far below the last digit anyone is shown.
    correction: f64,
}

impl Running {
    /// One more cell. Cells that do not parse as numbers are skipped, so
    /// `count` is the numeric count and the average it feeds agrees with the
    /// sum beside it.
    pub fn plus(mut self, cell: &str) -> Self {
        let Some(value) = parse_number(cell) else { return self };
        self.totals.min =
            if self.totals.count == 0 { value } else { self.totals.min.min(value) };
        self.totals.max =
            if self.totals.count == 0 { value } else { self.totals.max.max(value) };
        self.totals.decimals = self.totals.decimals.max(decimal_places(cell));
        self.totals.count += 1;

        let moved = self.sum + value;
        self.correction += if self.sum.abs() >= value.abs() {
            (self.sum - moved) + value
        } else {
            (value - moved) + self.sum
        };
        self.sum = moved;
        self
    }

    /// Absent when nothing in the block was a number, which is worth saying
    /// rather than reporting five zeroes.
    pub fn finished(self) -> Option<Totals> {
        (self.totals.count > 0)
            .then_some(Totals { sum: self.sum + self.correction, ..self.totals })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{load_fixture, section_named};
    use crate::model::Model;
    use crate::types::{format_fixed, format_significant};

    /// The event loop keeps a `ViewState` and rebuilds the grid from it each
    /// frame. The tests do the same, so each one reads like a sequence of user
    /// actions — and like the event loop, every step consumes the session and
    /// hands back the next one.
    struct Session {
        model: Model,
        edits: Edits,
        state: ViewState,
    }

    fn close(left: f64, right: f64) -> bool {
        (left - right).abs() < 1e-9
    }

    impl Session {
        fn open(fixture: &str) -> Self {
            let model = load_fixture(fixture);
            let edits = Edits::default();
            let state = ViewState {
                viewport: Viewport { data_rows: 20, grid_width: 120 },
                ..ViewState::default()
            };
            let grid = Grid::new(&model, &edits, &state);
            let state = state.clamp_selection(&grid);
            Self { model, edits, state }
        }

        fn grid(&self) -> Grid<'_> {
            Grid::new(&self.model, &self.edits, &self.state)
        }

        fn apply(self, transition: impl FnOnce(ViewState, &Grid<'_>) -> ViewState) -> Self {
            let Self { model, edits, state } = self;
            let grid = Grid::new(&model, &edits, &state);
            let state = transition(state, &grid);
            Self { model, edits, state }
        }

        /// Mirrors the event loop, where every cursor movement is settled by
        /// the anchor rule against the selection the movement started from.
        fn moved(
            self,
            transition: impl FnOnce(ViewState, &Grid<'_>) -> ViewState,
            extend: bool,
        ) -> Self {
            let Self { model, edits, state } = self;
            let before = state.selection;
            let grid = Grid::new(&model, &edits, &state);
            let state = transition(state, &grid).anchor_after_move(&before, extend);
            Self { model, edits, state }
        }

        fn searching(mut self, needle: &str) -> Self {
            self.state.search = needle.to_owned();
            self
        }

        fn anchored(mut self, col: usize, row: usize) -> Self {
            self.state.selection.anchor = Some(CellAddress { col, row });
            self
        }

        fn cell(&self, row: usize, col: usize) -> &str {
            self.model.doc.cell(row, col)
        }

        fn cursor_cell(&self) -> &str {
            self.cell(self.state.selection.row, self.state.selection.col)
        }

        fn range(&self) -> CellRange {
            self.state.selection.selected_range()
        }

        fn totals(&self) -> Option<Totals> {
            self.grid().measure_range(&self.range())
        }
    }

    #[test]
    fn the_grid_is_the_whole_file() {
        let session = Session::open("report.csv");
        let grid = session.grid();
        assert_eq!(grid.row_count(), session.model.doc.row_count());
        assert_eq!(grid.column_count(), session.model.doc.max_field_count);
    }

    #[test]
    fn row_n_is_file_line_n() {
        let session = Session::open("report.csv");
        assert_eq!(session.model.doc.line(95), 96);
        assert_eq!(session.cell(95, 0), "Function");
        assert_eq!(session.cell(95, 4), "CPU_TIME (seconds)");
    }

    #[test]
    fn blank_lines_are_rows_of_their_own() {
        let session = Session::open("report.csv");
        assert!(session.model.doc.row_blank(0));
        assert_eq!(session.cell(0, 0), "");
    }

    #[test]
    fn a_column_letter_means_the_same_thing_top_to_bottom() {
        let session = Session::open("report.csv");
        assert_eq!(session.cell(5, 0), "Target Path:");
        assert_eq!(session.cell(83, 0), "LU_factor");
        // A detail row, 60 lines later.
        assert_eq!(session.cell(96, 0), "LU_factor");
    }

    #[test]
    fn text_runs_on_over_the_empty_cells_to_its_right() {
        let session = Session::open("report.csv");
        let grid = session.grid();

        // Line 2 is a banner alone on its row, so it may use the whole width.
        assert_eq!(grid.spill_columns(1, 0), 4);
        // Line 6 puts a path in B, so A stops at its own edge and B runs on.
        assert_eq!(session.cell(5, 1), "/home/eshan/apps/scimark2_64static");
        assert_eq!(grid.spill_columns(5, 0), 0);
        assert_eq!(grid.spill_columns(5, 1), 3);
        // Line 40 fills A, B and C, so nothing has anywhere to go.
        assert_eq!(grid.spill_columns(39, 0), 0);
        assert_eq!(grid.spill_columns(39, 1), 0);
        // The last column has nothing to its right.
        assert_eq!(grid.spill_columns(1, 4), 0);
    }

    #[test]
    fn a_cell_is_typed_on_its_own_not_by_the_column_it_sits_in() {
        // Column B is numeric inside the detail table, but line 96 is that
        // table's header. Reading the cell rather than the column is what keeps
        // the header from being right-aligned and coloured like a measurement.
        let session = Session::open("report.csv");
        let detail = section_named(&session.model, "Function Detail Data");
        assert_eq!(detail.columns[4].kind, CellType::Number);

        assert_eq!(classify_cell(session.cell(95, 4)), CellType::Text);
        assert_eq!(classify_cell(session.cell(96, 4)), CellType::Number);
        assert_eq!(classify_cell(session.cell(5, 1)), CellType::Path);
        assert_eq!(classify_cell(session.cell(0, 0)), CellType::Empty);
    }

    #[test]
    fn the_heatmap_is_scaled_inside_the_section_the_row_belongs_to() {
        let session = Session::open("report.csv");
        let grid = session.grid();

        // Column C holds the detail table's Line numbers, 32 to 160. It also
        // holds a thread ID of 708524 eighty lines above. Scoped to the
        // section, line 160 is the top of its range; scaled over the whole
        // column it would be invisible.
        assert_eq!(session.cell(171, 2), "160");
        assert_eq!(grid.heat_fraction(171, 2), Some(1.0));
        assert_eq!(session.cell(97, 2), "32");
        assert_eq!(grid.heat_fraction(97, 2), Some(0.0));
    }

    #[test]
    fn merged_blocks_share_one_scale_so_the_hot_one_is_the_one_that_glows() {
        // Every repeated-header block folded into the detail table is measured
        // against the same range, which is why Array2D's 0.05 stays dark next
        // to LU_factor's 10.82 instead of topping its own little block.
        let session = Session::open("report.csv");
        let grid = session.grid();
        assert_eq!(session.cell(96, 4), "10.8200");
        assert_eq!(grid.heat_fraction(96, 4), Some(1.0));
        assert_eq!(session.cell(165, 4), "0.0500");
        let cool = grid.heat_fraction(165, 4).expect("a numeric cell has heat");
        assert!(cool < 0.01);
    }

    #[test]
    fn a_column_with_no_spread_has_nothing_to_show() {
        // The thread ID is the only value in its column in its own section.
        let session = Session::open("report.csv");
        assert_eq!(session.cell(60, 2), "708524");
        assert_eq!(session.grid().heat_fraction(60, 2), None);
    }

    #[test]
    fn text_and_blank_rows_are_never_heat_mapped() {
        let session = Session::open("report.csv");
        let grid = session.grid();
        assert_eq!(grid.heat_fraction(96, 0), None, "a function name");
        assert_eq!(grid.heat_fraction(95, 4), None, "the header row");
        assert_eq!(grid.heat_fraction(0, 0), None, "between sections");
    }

    #[test]
    fn search_walks_the_whole_file_and_wraps_around() {
        let session = Session::open("report.csv")
            .searching("fft_inverse")
            .apply(|state, grid| state.find_match(grid, 1, true));
        assert_eq!(session.cursor_cell(), "FFT_inverse");
        let first_hit = session.state.selection.row;

        // The next hit is in a different section further down the file, which
        // one section at a time could never have reached.
        let session = session.apply(|state, grid| state.find_match(grid, 1, false));
        assert_eq!(session.cursor_cell(), "FFT_inverse");
        assert!(session.state.selection.row > first_hit);
        assert_ne!(
            session.model.section_index_for_row(session.state.selection.row),
            session.model.section_index_for_row(first_hit)
        );

        let session = session.apply(|state, grid| state.find_match(grid, -1, false));
        assert_eq!(session.state.selection.row, first_hit);
    }

    #[test]
    fn a_search_miss_leaves_the_cursor_alone_and_says_so() {
        let session = Session::open("report.csv")
            .searching("fft_inverse")
            .apply(|state, grid| state.find_match(grid, 1, true));
        let before = session.state.selection;
        let session = session
            .searching("no such text anywhere")
            .apply(|state, grid| state.find_match(grid, 1, false));
        assert_eq!(session.state.selection.row, before.row);
        assert_eq!(session.state.selection.col, before.col);
        let message = session.state.prompt.message.as_deref().unwrap_or_default();
        assert!(message.starts_with("no match"), "{message}");
    }

    #[test]
    fn goto_accepts_a1_addresses_and_refuses_the_rest() {
        // One grid means one address space: E97 is the same cell for everyone.
        let session = Session::open("report.csv")
            .apply(|state, grid| state.goto_address(grid, "e97"));
        assert_eq!(session.state.selection.col, 4);
        assert_eq!(session.state.selection.row, 96);
        assert_eq!(session.cursor_cell(), "10.8200");
        assert_eq!(session.state.prompt.message, None);

        let session = session.apply(|state, grid| state.goto_address(grid, "Z9999"));
        assert_eq!(session.state.selection.col, 4, "unchanged");
        let message = session.state.prompt.message.as_deref().unwrap_or_default();
        assert!(message.contains("outside"), "{message}");

        let session = session.apply(|state, grid| state.goto_address(grid, "banana"));
        let message = session.state.prompt.message.as_deref().unwrap_or_default();
        assert!(message.starts_with("expected"), "{message}");
    }

    #[test]
    fn the_cursor_stays_inside_the_grid() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.move_cursor(grid, -5, -5));
        assert_eq!(session.state.selection.row, 0);
        assert_eq!(session.state.selection.col, 0);

        let session = session.apply(|state, grid| state.cursor_to_grid_edge(grid, 1));
        let (rows, columns) = (session.grid().row_count(), session.grid().column_count());
        assert_eq!(session.state.selection.row, rows - 1);
        assert_eq!(session.state.selection.col, columns - 1);

        let session = session.apply(|state, grid| state.move_cursor(grid, 999, 999));
        assert_eq!(session.state.selection.row, rows - 1);
        assert_eq!(session.state.selection.col, columns - 1);
    }

    #[test]
    fn a_wide_file_scrolls_sideways_with_no_column_held_back() {
        let session = Session::open("pcm_core.csv");
        assert_eq!(session.grid().column_count(), 513);
        assert_eq!(session.state.selection.col_scroll, 0);

        let session = session.apply(|state, grid| state.set_cursor(grid, 40, 400));
        assert_eq!(session.state.selection.col, 400);
        assert!(session.state.selection.col_scroll > 0);
        assert!(session.state.selection.col_scroll <= 400);
        let visible = session
            .grid()
            .last_visible_column(&session.state.selection, session.state.viewport.grid_width);
        assert!(400 <= visible);

        // Column A scrolls away like any other and comes back the same way.
        let session = session.apply(|state, grid| state.set_cursor(grid, 40, 0));
        assert_eq!(session.state.selection.col, 0);
        assert_eq!(session.state.selection.col_scroll, 0);
    }

    #[test]
    fn widening_the_viewport_pulls_hidden_left_columns_back_into_view() {
        let mut session = Session::open("report.csv");
        // At 18 cells wide, five columns (minimum 3 + 1 rule each) cannot all fit.
        session.state.viewport = Viewport { data_rows: 20, grid_width: 18 };
        session = session.apply(|state, grid| state.goto_address(grid, "E97:E107"));
        assert!(session.state.selection.col_scroll > 0);

        session.state.viewport = Viewport { data_rows: 20, grid_width: 96 };
        session = session.apply(ViewState::clamp_selection);
        assert_eq!(session.state.selection.col_scroll, 0);
    }

    #[test]
    fn five_wide_columns_all_fit_when_grid_width_is_96() {
        let mut session = Session::open("report.csv");
        session.state.viewport = Viewport { data_rows: 20, grid_width: 96 };
        let grid = session.grid();
        let last = grid.last_visible_column(&session.state.selection, 96);
        assert_eq!(last, 4);
    }

    #[test]
    fn sections_are_landmarks_the_cursor_jumps_between() {
        // `]` lands on the first row of the next block, banner included, rather
        // than swapping out what is on screen. The cursor opens on the blank
        // first line, so the first step reaches the opening banner.
        let session = Session::open("report.csv")
            .apply(|state, grid| state.step_section(grid, 1));
        assert_eq!(session.state.selection.row, session.model.sections[0].first_row);
        assert_eq!(
            session.cell(session.state.selection.row, 0),
            "AMD uProf (Version:6.1.0.0)"
        );

        let session = session.apply(|state, grid| state.step_section(grid, 1));
        assert_eq!(session.state.selection.row, session.model.sections[1].first_row);
        assert_eq!(session.cell(session.state.selection.row, 0), "EXECUTION");

        let session = session.apply(|state, grid| state.step_section(grid, -1));
        assert_eq!(session.state.selection.row, session.model.sections[0].first_row);
    }

    #[test]
    fn stepping_sections_wraps_in_both_directions() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.select_section(grid, 0))
            .apply(|state, grid| state.step_section(grid, -1));
        let last = session.model.sections.last().map_or(0, |s| s.first_row);
        assert_eq!(session.state.selection.row, last);

        let session = session.apply(|state, grid| state.step_section(grid, 1));
        let first = session.model.sections.first().map_or(0, |s| s.first_row);
        assert_eq!(session.state.selection.row, first);
    }

    #[test]
    fn a_cursor_resting_between_two_sections_still_goes_somewhere() {
        // Line 81 is blank and belongs to no section.
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 80, 0));
        assert_eq!(session.model.section_index_for_row(80), None);
        let session = session.apply(|state, grid| state.step_section(grid, 1));
        assert!(session.state.selection.row > 80);
        assert!(
            session.model.section_index_for_row(session.state.selection.row).is_some()
        );
    }

    #[test]
    fn selecting_a_section_scrolls_it_into_view() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.select_section(grid, 14));
        let landed = session.state.selection.row;
        assert_eq!(landed, session.model.sections[14].first_row);
        assert!(session.state.selection.row_scroll <= landed);
        let page = usize::try_from(session.state.viewport.data_rows).unwrap_or(0);
        assert!(landed < session.state.selection.row_scroll + page);
    }

    #[test]
    fn a_block_reads_the_same_whichever_corner_anchored_it() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 100, 1))
            .anchored(3, 96);

        let range = session.range();
        assert_eq!(range.first_row, 96);
        assert_eq!(range.last_row, 100);
        assert_eq!(range.first_col, 1);
        assert_eq!(range.last_col, 3);
        assert_eq!(range.cell_count(), 15);
        assert!(range.contains(98, 2));
        assert!(!range.contains(98, 4));

        let other = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 3))
            .anchored(1, 100)
            .range();
        assert_eq!(other, range);
    }

    #[test]
    fn one_cell_is_not_a_block() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 100, 1))
            .anchored(3, 96)
            .apply(|state, _| state.clear_range());
        assert!(!session.state.selection.has_range());
        assert_eq!(session.range().cell_count(), 1);
    }

    #[test]
    fn shift_extends_the_block_and_a_plain_move_drops_it() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .moved(|state, grid| state.move_cursor(grid, 3, 0), true);
        assert!(session.state.selection.has_range());
        let range = session.range();
        // The anchor opened where the cursor was.
        assert_eq!(range.first_row, 96);
        assert_eq!(range.last_row, 99);
        assert_eq!(range.first_col, 4);
        assert_eq!(range.last_col, 4);

        let further = session.moved(|state, grid| state.move_cursor(grid, 2, 0), true);
        assert_eq!(further.range().first_row, 96);
        assert_eq!(further.range().last_row, 101);
    }

    #[test]
    fn an_unshifted_move_collapses_the_block() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .moved(|state, grid| state.move_cursor(grid, 3, 0), true)
            .moved(|state, grid| state.move_cursor(grid, 1, 0), false);
        assert!(!session.state.selection.has_range());
        assert_eq!(session.state.selection.anchor, None);
    }

    #[test]
    fn v_holds_the_anchor_open_through_ordinary_movement() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .apply(|state, _| state.begin_visual());
        assert!(session.state.selection.sticky);

        let session = session.moved(|state, grid| state.move_cursor(grid, 4, 0), false);
        assert!(session.state.selection.has_range());
        assert_eq!(session.range().first_row, 96);
        assert_eq!(session.range().last_row, 100);
    }

    #[test]
    fn v_lets_go_on_esc() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .apply(|state, _| state.begin_visual())
            .moved(|state, grid| state.move_cursor(grid, 4, 0), false)
            .apply(|state, _| state.clear_range());
        assert!(!session.state.selection.sticky);
        let session = session.moved(|state, grid| state.move_cursor(grid, 1, 0), false);
        assert!(!session.state.selection.has_range());
    }

    #[test]
    fn selecting_a_column_inside_its_own_block() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .apply(ViewState::select_column_in_section);
        let detail = section_named(&session.model, "Function Detail Data");

        let range = session.range();
        assert_eq!(range.first_row, detail.first_row);
        assert_eq!(range.last_row, detail.last_row);
        assert_eq!(range.first_col, 4);
        assert_eq!(range.last_col, 4);
        // Selecting a block has to show it, not park the cursor on the last
        // line with everything it opened hidden underneath.
        assert_eq!(session.state.selection.row_scroll, range.first_row);
    }

    #[test]
    fn a_row_between_blocks_has_no_column_to_take() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 80, 4))
            .apply(|state, _| state.clear_range())
            .apply(ViewState::select_column_in_section);
        assert!(!session.state.selection.has_range());
        assert!(session.state.prompt.message.is_some());
    }

    #[test]
    fn totals_over_a_selected_block() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .apply(ViewState::select_column_in_section);

        let totals = session.totals().expect("the block holds numbers");
        // Sixty numbers, though the block also spans a banner, nine repeated
        // headers and the blank rows between them. None of those are numbers.
        assert_eq!(totals.count, 60);
        assert!(close(totals.min, 0.01));
        assert!(close(totals.max, 10.82));
        assert_eq!(totals.decimals, 4);
        assert!(close(totals.average(), 0.855));

        // Accumulated naively these sixty four-place values miss 51.3, and the
        // miss survives into the fourth decimal place the file itself wrote.
        assert_eq!(format_fixed(totals.sum, totals.decimals), "51.3");
    }

    #[test]
    fn an_average_carries_more_precision_than_its_inputs() {
        // The Line column is whole numbers, so printing the average at the
        // input's own scale would round 79.0588 to 79 and throw away the rest.
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 97, 2))
            .apply(ViewState::select_column_in_section);
        let lines = session.totals().expect("the Line column holds numbers");
        assert_eq!(lines.count, 51);
        assert_eq!(lines.decimals, 0);
        assert_eq!(format_fixed(lines.sum, lines.decimals), "4032");
        assert_eq!(format_significant(lines.average(), 6), "79.0588");
    }

    #[test]
    fn a_block_holding_no_numbers_has_nothing_to_report() {
        let session = Session::open("report.csv").apply(|state, grid| {
            state.select_range(
                grid,
                CellRange { first_row: 4, last_row: 9, first_col: 0, last_col: 0 },
            )
        });
        assert_eq!(session.totals(), None);
    }

    #[test]
    fn text_and_blanks_beside_the_numbers_are_skipped_not_counted() {
        // Columns A to E of the ten summary rows: ten numbers among thirty
        // cells of names, paths and blanks.
        let session = Session::open("report.csv").apply(|state, grid| {
            state.select_range(
                grid,
                CellRange { first_row: 83, last_row: 92, first_col: 0, last_col: 4 },
            )
        });
        let summary = session.totals().expect("the summary holds numbers");
        assert_eq!(summary.count, 10);
        assert!(close(summary.sum, 25.67));
    }

    #[test]
    fn goto_selects_a_block_when_given_two_addresses() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.goto_address(grid, "e97:e107"));
        assert!(session.state.selection.has_range());
        let range = session.range();
        assert_eq!(range.first_row, 96);
        assert_eq!(range.last_row, 106);
        assert_eq!(range.first_col, 4);
        assert_eq!(range.last_col, 4);
        assert_eq!(session.state.prompt.message, None);

        let single = session.apply(|state, grid| state.goto_address(grid, "A1"));
        assert!(!single.state.selection.has_range());
    }

    #[test]
    fn either_half_of_a_range_being_outside_the_sheet_is_refused() {
        let session = Session::open("report.csv")
            .apply(|state, grid| state.goto_address(grid, "E97:E9999"));
        let message = session.state.prompt.message.as_deref().unwrap_or_default();
        assert!(message.contains("outside"), "{message}");
    }

    #[test]
    fn extending_to_the_end_of_a_run_stops_where_the_run_does() {
        // Line 97 opens LU_factor's block and lines 98 to 107 are its source
        // rows. Line 108 is blank, which is where the run of numbers ends.
        let session = Session::open("report.csv")
            .apply(|state, grid| state.set_cursor(grid, 96, 4))
            .apply(|state, grid| state.extend_to_run_edge(grid, 1, 0));
        assert!(session.state.selection.has_range());
        assert_eq!(session.range().first_row, 96);
        assert_eq!(session.range().last_row, 106);
        assert_eq!(session.cell(106, 4), "7.2900");
    }

    #[test]
    fn from_a_blank_cell_a_run_reaches_the_next_cell_holding_something() {
        let session = Session::open("report.csv")
            .apply(|state, _| state.clear_range())
            .apply(|state, grid| state.set_cursor(grid, 107, 4));
        assert_eq!(session.cell(107, 4), "");
        let session = session.apply(|state, grid| state.extend_to_run_edge(grid, 1, 0));
        assert_eq!(session.state.selection.row, 108);
        assert_eq!(session.cell(108, 4), "CPU_TIME (seconds)");
    }

    #[test]
    fn whole_columns_whole_rows_and_the_whole_sheet() {
        let session = Session::open("report.csv");
        let rows = session.grid().row_count();
        let columns = session.grid().column_count();

        let session = session.apply(|state, grid| state.select_column(grid, 4));
        assert_eq!(session.range().first_row, 0);
        assert_eq!(session.range().last_row, rows - 1);
        assert_eq!(session.range().cell_count(), rows);

        let session = session.apply(|state, grid| state.select_row(grid, 96));
        assert_eq!(session.range().first_col, 0);
        assert_eq!(session.range().cell_count(), columns);

        let session = session.apply(ViewState::select_all);
        assert_eq!(session.range().cell_count(), rows * columns);
        // Every number in the file, whatever it happens to mean.
        assert!(session.totals().is_some());
    }
}
