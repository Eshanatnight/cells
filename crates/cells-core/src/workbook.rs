//! Every open file, plus the part of the view they share.
//!
//! Where you are in a file belongs to that file, so the cursor lives on the
//! sheet; what you are searching for and whether the heat is on describe how
//! you are reading rather than any one file, so they live on the workbook.

use crate::document::{FileStamp, stat_file};
use crate::edit::{CellEdit, Edits};
use crate::model::Model;
use crate::schema::{Compression, TableSchema};
use crate::types::CellAddress;
use crate::view::{CellInput, Prompt, Selection, Toggles, ViewState, Viewport};

/// One committed change.
///
/// A change covers several cells so that emptying a selected block is one step
/// back rather than one per cell. What the cells held before is not recorded,
/// because it is not needed: the overlay is derived from the records the
/// history currently stands in front of, so stepping back past one is the whole
/// of undoing it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditRecord {
    pub cells: Vec<CellEdit>,
    /// Where the change was made, so undo can go back to it.
    pub cursor: CellAddress,
}

/// A file's own past, in the shape of a vim buffer's.
///
/// `position` is how far through the records the document currently stands, so
/// redo is whatever lies past it. `saved_at` is where that stood at the last
/// successful write, which is the only thing that decides whether the file is
/// dirty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    pub records: Vec<EditRecord>,
    pub position: usize,
    pub saved_at: Option<usize>,
}

impl Default for History {
    fn default() -> Self {
        Self { records: Vec::new(), position: 0, saved_at: Some(0) }
    }
}

impl History {
    /// The cells this history has changed, as of where it now stands.
    ///
    /// Everything undo and redo do is move `position`; the overlay that comes
    /// out of here afterwards is the one the new position implies. Nothing is
    /// re-parsed and no document is rebuilt, which is why an edit costs the
    /// same on a twelve-million-row sheet as on a report.
    pub fn overlay(&self) -> Edits {
        Edits::of(
            self.records
                .get(..self.position)
                .unwrap_or_default()
                .iter()
                .flat_map(|record| record.cells.iter()),
        )
    }
}

/// One open file.
///
/// The model is absent until the tab is first visited: a session may name a
/// dozen reports and read two of them, and parsing the other ten costs a
/// startup nobody asked for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sheet {
    pub path: String,
    pub model: Option<Model>,
    pub cursor: Selection,
    pub history: History,
    /// What the file looked like when it was read, so a save can tell that
    /// something rewrote the report while it was open.
    pub stamp: Option<FileStamp>,
    /// Present only for a sheet read from Parquet, and holding types alone: the
    /// column names live in the document's header row like any other cell.
    /// Absent for a CSV sheet, which is what tells a Parquet write it has types
    /// to infer.
    pub schema: Option<TableSchema>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Workbook {
    pub sheets: Vec<Sheet>,
    pub active: usize,
    pub toggles: Toggles,
    pub prompt: Prompt,
    /// Measured from the terminal each frame, never remembered.
    pub viewport: Viewport,
    pub search: String,
    /// A cell can only be typed into on the sheet you are looking at, and there
    /// is no way to leave that sheet without finishing, so this belongs beside
    /// the prompt rather than on any one sheet.
    pub input: Option<CellInput>,
    pub delimiter: u8,
    /// How a Parquet write compresses. Beside the delimiter because both
    /// describe how a file gets written rather than anything about the file
    /// being read.
    pub compression: Compression,
}

pub fn make_workbook(paths: Vec<String>) -> Workbook {
    Workbook {
        sheets: paths.into_iter().map(|path| Sheet { path, ..Sheet::default() }).collect(),
        delimiter: b',',
        ..Workbook::default()
    }
}

impl Workbook {
    /// The active sheet's view: its cursor joined to the shared state.
    ///
    /// Derived for the length of one event and thrown away again, which is what
    /// lets every [`ViewState`] transition work unchanged while the `Workbook`
    /// stays the only copy.
    pub fn active_view(&self) -> ViewState {
        ViewState {
            selection: self.sheets.get(self.active).map(|sheet| sheet.cursor).unwrap_or_default(),
            toggles: self.toggles,
            prompt: self.prompt.clone(),
            viewport: self.viewport,
            search: self.search.clone(),
            input: self.input.clone(),
        }
    }

    /// Puts a transition's result back.
    ///
    /// The cursor lands on the active sheet and the rest stays shared, so
    /// switching away and returning finds the cursor where it was left.
    pub fn with_view(mut self, state: ViewState) -> Self {
        if let Some(sheet) = self.sheets.get_mut(self.active) {
            sheet.cursor = state.selection;
        }
        Self {
            toggles: state.toggles,
            prompt: state.prompt,
            viewport: state.viewport,
            search: state.search,
            input: state.input,
            ..self
        }
    }

    /// Absent only for a sheet that has never been visited.
    ///
    /// The app commits a switch only once the file behind it is parsed, so the
    /// active sheet always has one and every frame has something to draw.
    pub fn active_model(&self) -> Option<&Model> {
        self.sheets.get(self.active)?.model.as_ref()
    }

    /// What has been typed into the active sheet, derived for the length of one
    /// event the way [`Self::active_view`] is.
    pub fn active_edits(&self) -> Edits {
        self.sheet_edits(self.active)
    }

    pub fn sheet_edits(&self, index: usize) -> Edits {
        self.sheets.get(index).map_or_else(Edits::default, |sheet| sheet.history.overlay())
    }

    pub fn sheet_loaded(&self, index: usize) -> bool {
        self.sheets.get(index).is_some_and(|sheet| sheet.model.is_some())
    }

    pub fn put_sheet_model(
        mut self,
        index: usize,
        model: Model,
        schema: Option<TableSchema>,
    ) -> Self {
        if let Some(sheet) = self.sheets.get_mut(index) {
            sheet.model = Some(model);
            sheet.stamp = stat_file(&sheet.path);
            sheet.schema = schema;
        }
        self
    }

    /// Puts a model back without touching anything else about the sheet.
    ///
    /// For a lazy sheet that has decoded a different run of rows: the file has
    /// not been reopened, so the stamp and the schema are the ones it already
    /// had, and treating a scroll as a load would say the file changed on disk.
    pub fn with_sheet_model(mut self, index: usize, model: Model) -> Self {
        if let Some(sheet) = self.sheets.get_mut(index) {
            sheet.model = Some(model);
        }
        self
    }

    /// Where a step lands.
    ///
    /// Wraps at both ends the way stepping a section does, so `}` on the last
    /// file comes round to the first. Kept apart from taking the step because
    /// the app has to get the file parsed before it can commit to arriving.
    pub const fn next_file(&self, direction: i32) -> usize {
        let count = self.sheets.len();
        if count < 2 {
            return self.active;
        }
        // Stepping back is stepping forward by all but one, which wraps both
        // ways without ever taking an index below zero.
        let step = if direction >= 0 { 1 } else { count - 1 };
        (self.active + step) % count
    }

    /// A digit past the last file leaves the active sheet alone and says so.
    pub fn select_file(mut self, index: usize) -> Self {
        if index >= self.sheets.len() {
            self.prompt.message = Some(format!(
                "there is no file {} ({} open)",
                index + 1,
                self.sheets.len()
            ));
            return self;
        }
        self.prompt.message = None;
        self.active = index;
        self
    }

    /// Undo and redo both land on the cell that moved, with nothing selected,
    /// so what changed is what you are looking at.
    fn cursor_to(mut self, at: CellAddress) -> Self {
        let active = self.active;
        if let Some(sheet) = self.sheets.get_mut(active) {
            sheet.cursor = Selection {
                row: at.row,
                col: at.col,
                anchor: None,
                sticky: false,
                ..sheet.cursor
            };
        }
        self
    }

    /// Records those cells as one change to the active sheet.
    ///
    /// Nothing is written into the document: what a cell holds is the record
    /// stack read back, so committing is pushing one entry. Committing nothing
    /// is a no-op, and committing after an undo drops whatever was waiting to
    /// be redone.
    pub fn commit_edits(mut self, edits: Vec<CellEdit>) -> Self {
        if edits.is_empty() || !self.sheet_loaded(self.active) {
            return self;
        }
        let Some(cursor) = edits.first().map(|first| CellAddress {
            col: first.col,
            row: first.row,
        }) else {
            return self;
        };
        let record = EditRecord { cells: edits, cursor };

        let active = self.active;
        if let Some(history) = self.sheets.get_mut(active).map(|sheet| &mut sheet.history) {
            // Anything that was waiting to be redone is gone, and if the file
            // as it was last written lived in there, there is no longer a way
            // back to it.
            history.records.truncate(history.position);
            if history.saved_at.is_some_and(|saved| saved > history.position) {
                history.saved_at = None;
            }
            history.records.push(record);
            history.position = history.records.len();
        }
        self.prompt.message = None;
        self
    }

    /// One step back through the active sheet's own history, landing the cursor
    /// on the cell that moved.
    ///
    /// Stepping back is the whole of undoing: the overlay is derived from the
    /// records in front of `position`, so moving it is what takes the change
    /// away. Never changes which file you are on.
    pub fn undo(mut self) -> Self {
        if !self.sheet_loaded(self.active) {
            return self;
        }
        let active = self.active;
        let step = self.sheets.get_mut(active).and_then(|sheet| {
            let history = &mut sheet.history;
            history.position = history.position.checked_sub(1)?;
            history.records.get(history.position).map(|record| record.cursor)
        });
        let Some(at) = step else {
            self.prompt.message = Some("already at the oldest change".to_owned());
            return self;
        };
        self.prompt.message = None;
        self.cursor_to(at)
    }

    /// One step forward, landing the cursor on the cell that moved.
    pub fn redo(mut self) -> Self {
        if !self.sheet_loaded(self.active) {
            return self;
        }
        let active = self.active;
        let step = self.sheets.get_mut(active).and_then(|sheet| {
            let history = &mut sheet.history;
            let cursor = history.records.get(history.position)?.cursor;
            history.position += 1;
            Some(cursor)
        });
        let Some(at) = step else {
            self.prompt.message = Some("already at the newest change".to_owned());
            return self;
        };
        self.prompt.message = None;
        self.cursor_to(at)
    }

    /// Derived, never flagged.
    ///
    /// A sheet is dirty when its history stands somewhere other than where it
    /// stood at the last write, so undoing back to that point makes the file
    /// clean again.
    pub fn sheet_dirty(&self, index: usize) -> bool {
        self.sheets
            .get(index)
            .is_some_and(|sheet| sheet.history.saved_at != Some(sheet.history.position))
    }

    pub fn any_dirty(&self) -> bool {
        (0..self.sheets.len()).any(|index| self.sheet_dirty(index))
    }

    /// The paths of every file with unsaved changes, for the message that stops
    /// `q`.
    pub fn dirty_paths(&self) -> Vec<String> {
        self.sheets
            .iter()
            .enumerate()
            .filter(|&(index, _)| self.sheet_dirty(index))
            .map(|(_, sheet)| sheet.path.clone())
            .collect()
    }

    /// Records that the active sheet now matches what is on disk.
    pub fn mark_saved(mut self, stamp: Option<FileStamp>) -> Self {
        let active = self.active;
        if let Some(sheet) = self.sheets.get_mut(active) {
            sheet.history.saved_at = Some(sheet.history.position);
            sheet.stamp = stamp;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::splice_cells;
    use crate::fixture::parse_csv;
    use crate::types::CellAddress;
    use crate::view::{CellRange, Grid, PromptKind};

    /// Two files of different shapes, so a cursor that survived a switch can be
    /// told apart from one that was quietly reset, and so the grid can be
    /// caught following the active file rather than the first one.
    fn two_files() -> Workbook {
        make_workbook(vec!["first.csv".to_owned(), "second.csv".to_owned()])
            .put_sheet_model(0, parse_csv("a,b,c\n1,2,3\n4,5,6\n"), None)
            .put_sheet_model(1, parse_csv("x,y\n7,8\n"), None)
    }

    fn one_file(text: &str) -> Workbook {
        make_workbook(vec!["sheet.csv".to_owned()]).put_sheet_model(0, parse_csv(text), None)
    }

    /// The bytes a save would write, which is where a splice happens now.
    fn source_of(book: &Workbook) -> String {
        book.active_model()
            .map(|model| {
                let spliced = splice_cells(&model.doc, book.active_edits().as_slice());
                String::from_utf8_lossy(&spliced).into_owned()
            })
            .unwrap_or_default()
    }

    /// Mirrors the event loop: derive the active view and the overlay, run one
    /// transition over them, put the result back.
    fn step(
        book: Workbook,
        transition: impl FnOnce(ViewState, &Grid<'_>) -> ViewState,
    ) -> Workbook {
        let view = book.active_view();
        let edits = book.active_edits();
        let next = {
            let model = book.active_model().expect("the active sheet is loaded");
            let grid = Grid::new(model, &edits, &view);
            transition(view, &grid)
        };
        book.with_view(next)
    }

    fn at(book: Workbook, row: usize, col: usize) -> Workbook {
        let mut view = book.active_view();
        view.selection.row = row;
        view.selection.col = col;
        book.with_view(view)
    }

    fn type_text(book: Workbook, text: &str) -> Workbook {
        step(book, |state, grid| state.begin_insert(grid, false).insert_text(text))
    }

    fn commit(book: Workbook) -> Workbook {
        let view = book.active_view();
        let typed = book.active_edits();
        let edits = {
            let model = book.active_model().expect("the active sheet is loaded");
            let grid = Grid::new(model, &typed, &view);
            view.pending_edits(&grid)
        };
        book.with_view(view.end_insert()).commit_edits(edits)
    }

    /// What a cell reads as now, which is the overlay before the document.
    fn cell_of(book: &Workbook, row: usize, col: usize) -> String {
        book.active_model()
            .map(|model| book.active_edits().cell(&model.doc, row, col).to_owned())
            .unwrap_or_default()
    }

    #[test]
    fn the_workbook_holds_every_file_named_in_order() {
        let book = two_files();
        assert_eq!(book.sheets.len(), 2);
        assert_eq!(book.sheets[0].path, "first.csv");
        assert_eq!(book.sheets[1].path, "second.csv");
        assert_eq!(book.active, 0);
    }

    #[test]
    fn a_sheet_holds_no_model_until_one_is_put_in_it() {
        let book = make_workbook(vec!["first.csv".to_owned(), "second.csv".to_owned()]);
        assert!(!book.sheet_loaded(0));
        assert!(book.active_model().is_none());

        let book = book.put_sheet_model(0, parse_csv("a,b\n1,2\n"), None);
        assert!(book.sheet_loaded(0));
        assert!(book.active_model().is_some());
        // The file behind the second tab is still unread, which is the whole
        // point of naming a dozen reports and opening two.
        assert!(!book.sheet_loaded(1));
    }

    #[test]
    fn stepping_between_files_wraps_at_both_ends() {
        let book = two_files();
        assert_eq!(book.next_file(1), 1);
        assert_eq!(book.next_file(-1), 1);

        let book = book.select_file(1);
        assert_eq!(book.next_file(1), 0);
        assert_eq!(book.next_file(-1), 0);
    }

    #[test]
    fn a_lone_file_has_nowhere_to_step() {
        let book = one_file("a\n1\n");
        assert_eq!(book.next_file(1), 0);
        assert_eq!(book.next_file(-1), 0);
    }

    #[test]
    fn a_digit_past_the_last_file_stays_put_and_says_so() {
        let book = two_files().select_file(6);
        assert_eq!(book.active, 0);
        assert_eq!(book.prompt.message.as_deref(), Some("there is no file 7 (2 open)"));

        // Arriving somewhere clears the complaint.
        let arrived = book.select_file(1);
        assert_eq!(arrived.active, 1);
        assert_eq!(arrived.prompt.message, None);
    }

    #[test]
    fn each_file_keeps_its_own_cursor() {
        let book = step(two_files(), |state, grid| state.move_cursor(grid, 2, 1));
        assert_eq!(book.active_view().selection.row, 2);

        let book = book.select_file(1);
        assert_eq!(book.active_view().selection.row, 0);
        assert_eq!(book.active_view().selection.col, 0);

        let book = step(book, |state, grid| state.move_cursor(grid, 1, 1));
        let book = book.select_file(0);
        assert_eq!(book.active_view().selection.row, 2);
        assert_eq!(book.active_view().selection.col, 1);

        // Returning finds the other one where it was left.
        let book = book.select_file(1);
        assert_eq!(book.active_view().selection.row, 1);
        assert_eq!(book.active_view().selection.col, 1);
    }

    #[test]
    fn the_search_and_the_toggles_are_shared_across_files() {
        let mut state = two_files().active_view();
        state.search = "fft".to_owned();
        state.toggles.heatmap = false;
        let book = two_files().with_view(state).select_file(1);
        assert_eq!(book.active_view().search, "fft");
        assert!(!book.active_view().toggles.heatmap);
    }

    #[test]
    fn a_view_goes_into_the_workbook_and_comes_back_unchanged() {
        let book = two_files();
        let mut state = book.active_view();
        state.selection.row = 1;
        state.selection.col = 2;
        state.selection.anchor = Some(CellAddress { col: 0, row: 0 });
        state.selection.sticky = true;
        state.selection.row_scroll = 1;
        state.toggles.help = true;
        state.prompt.kind = PromptKind::Goto;
        state.prompt.text = "C4".to_owned();
        state.prompt.message = Some("no match".to_owned());
        state.viewport.data_rows = 7;
        state.search = "needle".to_owned();

        let back = book.with_view(state.clone()).active_view();
        assert_eq!(back, state);
    }

    #[test]
    fn the_grid_follows_the_active_file() {
        let book = two_files();
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        assert_eq!(Grid::new(model, &edits, &view).column_count(), 3);
        assert_eq!(Grid::new(model, &edits, &view).row_count(), 3);

        let book = book.select_file(1);
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let grid = Grid::new(model, &edits, &view);
        // Column widths are measured across a whole file, so the letters mean
        // something different here than they did next door. That is why the
        // files stay separate models rather than one stacked sheet.
        assert_eq!(grid.column_count(), 2);
        assert_eq!(grid.row_count(), 2);
        assert_eq!(grid.cell(1, 1), "8");
    }

    #[test]
    fn a_committed_edit_is_read_back_through_the_overlay_not_written_into_the_file() {
        let book = commit(type_text(at(one_file("a,b\n1,2\n"), 1, 1), "1234567890"));
        let model = book.active_model().expect("loaded");

        assert_eq!(cell_of(&book, 1, 1), "1234567890");
        assert_eq!(source_of(&book), "a,b\n1,1234567890\n");

        // The document itself never moved. Re-tokenising a gigabyte on every
        // keystroke is what this buys back, and it is the whole reason a large
        // sheet is editable at all.
        assert_eq!(model.doc.cell(1, 1), "2");
        assert_eq!(String::from_utf8_lossy(model.doc.source()), "a,b\n1,2\n");
        assert_eq!(model.column_width[1], 1);

        // The width the grid fits still covers what was typed, because it is
        // measured from the file and then widened by the overlay.
        let view = book.active_view();
        let edits = book.active_edits();
        let grid = Grid::new(model, &edits, &view);
        assert_eq!(grid.column_width(1), 10);
    }

    #[test]
    fn a_column_fits_what_was_typed_and_never_narrows_past_what_the_file_measured() {
        let width_of = |book: &Workbook, col: usize| {
            let view = book.active_view();
            let edits = book.active_edits();
            let model = book.active_model().expect("loaded");
            Grid::new(model, &edits, &view).column_width(col)
        };

        // Column B holds a ten-wide value, so the file measures it at ten.
        let book = one_file("a,b\n1,1234567890\n");
        assert_eq!(width_of(&book, 1), 10);

        // Something wider widens it, though nothing was re-measured.
        let widened = commit(type_text(at(book.clone(), 1, 1), "123456789012345"));
        assert_eq!(width_of(&widened, 1), 15);

        // Undoing takes the wide value away with the record it arrived in.
        assert_eq!(width_of(&widened.undo(), 1), 10);

        // Typing something narrower into the file's own widest cell does not
        // narrow the column: the file's measurement is the floor. Rescanning a
        // column to reclaim nine spaces would cost exactly what not rebuilding
        // buys, and a column that stays a little wide is invisible.
        let shortened = commit(type_text(at(book, 1, 1), "7"));
        assert_eq!(cell_of(&shortened, 1, 1), "7");
        assert_eq!(width_of(&shortened, 1), 10);
    }

    #[test]
    fn typing_what_the_cell_already_holds_is_not_a_change() {
        let book = commit(type_text(one_file("a,b\n"), "a"));
        assert!(!book.sheet_dirty(0));
        assert!(book.sheets[0].history.records.is_empty());
    }

    #[test]
    fn undo_returns_the_bytes_and_redo_brings_them_back() {
        let book = one_file("a,b\n1,2\n");
        let original = source_of(&book);

        let book = commit(type_text(at(book, 1, 0), "9"));
        let edited = source_of(&book);
        assert_eq!(edited, "a,b\n9,2\n");

        let book = book.undo();
        assert_eq!(source_of(&book), original);
        let book = book.redo();
        assert_eq!(source_of(&book), edited);
        let book = book.undo();
        assert_eq!(source_of(&book), original);
    }

    #[test]
    fn undo_and_redo_move_where_the_history_stands_and_touch_nothing_else() {
        let book = one_file("a,b\n1,2\n");
        let before = book.active_model().cloned().expect("loaded");

        let book = commit(type_text(at(book, 1, 0), "9"));
        assert_eq!(book.sheets[0].history.position, 1);
        assert_eq!(book.active_edits().as_slice().len(), 1);

        let book = book.undo();
        assert_eq!(book.sheets[0].history.position, 0);
        // The record is still there to be redone; only where the history
        // stands has changed.
        assert_eq!(book.sheets[0].history.records.len(), 1);
        assert!(book.active_edits().is_empty());
        assert_eq!(cell_of(&book, 1, 0), "1");

        let book = book.redo();
        assert_eq!(book.sheets[0].history.position, 1);
        assert_eq!(cell_of(&book, 1, 0), "9");

        // Through all of it the document is the one that was loaded.
        assert_eq!(book.active_model(), Some(&before));
    }

    #[test]
    fn the_later_of_two_edits_to_one_cell_is_what_it_reads_as() {
        let book = commit(type_text(at(one_file("a,b\n1,2\n"), 1, 1), "first"));
        let book = commit(type_text(at(book, 1, 1), "second"));
        assert_eq!(cell_of(&book, 1, 1), "second");
        assert_eq!(source_of(&book), "a,b\n1,second\n");

        // Stepping back past the second leaves the first standing.
        let book = book.undo();
        assert_eq!(cell_of(&book, 1, 1), "first");
        let book = book.undo();
        assert_eq!(cell_of(&book, 1, 1), "2");
    }

    #[test]
    fn undo_lands_the_cursor_on_the_cell_that_moved() {
        let book = commit(type_text(at(one_file("a,b\nc,d\n"), 1, 1), "X"));
        let book = at(book, 0, 0).undo();
        assert_eq!(book.sheets[0].cursor.row, 1);
        assert_eq!(book.sheets[0].cursor.col, 1);
    }

    #[test]
    fn dirty_is_derived_so_undoing_back_to_the_save_point_clears_it() {
        let book = one_file("a,b\n");
        assert!(!book.sheet_dirty(0));

        let book = commit(type_text(book, "X"));
        assert!(book.sheet_dirty(0));
        assert!(book.any_dirty());
        assert_eq!(book.dirty_paths(), vec!["sheet.csv".to_owned()]);

        let book = book.undo();
        assert!(!book.sheet_dirty(0));

        let book = book.redo();
        assert!(book.sheet_dirty(0));
        let book = book.mark_saved(None);
        assert!(!book.sheet_dirty(0));

        // Undoing away from a saved state is a change from what is on disk.
        let book = book.undo();
        assert!(book.sheet_dirty(0));
    }

    #[test]
    fn editing_after_an_undo_drops_the_redo_and_the_saved_state_with_it() {
        let book = commit(type_text(one_file("a,b\n"), "X")).mark_saved(None);
        assert!(!book.sheet_dirty(0));

        let book = commit(type_text(book.undo(), "Y"));
        assert_eq!(book.sheets[0].history.records.len(), 1);
        // What was written is no longer anywhere in the history, so there is no
        // way back to it and the sheet stays dirty until it is written again.
        assert!(book.sheet_dirty(0));
        let book = book.undo();
        assert!(book.sheet_dirty(0));
    }

    #[test]
    fn emptying_a_selected_block_is_one_step_back() {
        let book = one_file("a,b,c\nd,e,f\ng,h,i\n");
        let mut view = book.active_view();
        view.selection.anchor = Some(CellAddress { col: 1, row: 1 });
        let book = book.with_view(view);

        let view = book.active_view();
        let typed = book.active_edits();
        let edits = {
            let model = book.active_model().expect("loaded");
            view.clear_edits(&Grid::new(model, &typed, &view))
        };
        assert_eq!(edits.len(), 4);
        let book = book.commit_edits(edits);
        assert_eq!(source_of(&book), ",,c\n,,f\ng,h,i\n");
        assert_eq!(book.sheets[0].history.records.len(), 1);

        let book = book.undo();
        assert_eq!(source_of(&book), "a,b,c\nd,e,f\ng,h,i\n");
    }

    #[test]
    fn emptying_skips_the_cells_that_are_already_empty() {
        let book = one_file("a,,c\n");
        let mut view = book.active_view();
        view.selection.anchor = Some(CellAddress { col: 2, row: 0 });
        let book = book.with_view(view);

        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        assert_eq!(view.clear_edits(&Grid::new(model, &edits, &view)).len(), 2);
    }

    #[test]
    fn i_keeps_what_the_cell_holds_and_r_starts_from_nothing() {
        let book = at(one_file("hello,b\n"), 0, 0);
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let grid = Grid::new(model, &edits, &view);

        let kept = view.clone().begin_insert(&grid, true);
        let input = kept.input.expect("insert mode is on");
        assert_eq!(input.text, "hello");
        assert_eq!(input.caret, 5);

        let fresh = view.begin_insert(&grid, false);
        let input = fresh.input.expect("insert mode is on");
        assert!(input.text.is_empty());
        assert_eq!(input.caret, 0);
    }

    #[test]
    fn starting_to_type_drops_the_selection() {
        let book = one_file("a,b\nc,d\n");
        let mut view = book.active_view();
        view.selection.anchor = Some(CellAddress { col: 1, row: 1 });
        assert!(view.selection.has_range());

        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let typing = view.clone().begin_insert(&Grid::new(model, &edits, &view), true);
        assert_eq!(typing.selection.anchor, None);
    }

    #[test]
    fn the_caret_steps_over_whole_characters() {
        // The i is two bytes.
        let book = type_text(one_file("a\n"), "na\u{ef}ve");
        let state = book.active_view();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("na\u{ef}ve".to_owned()));
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(6));

        let state = state.move_caret(-1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(5));
        let state = state.move_caret(-1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(4));
        // Over the two-byte character.
        let state = state.move_caret(-1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(2));

        let state = state.delete_back();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("n\u{ef}ve".to_owned()));
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(1));
        // Forward over the two-byte character takes both of its bytes.
        let state = state.delete_forward();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("nve".to_owned()));
    }

    #[test]
    fn typing_inserts_where_the_caret_is() {
        let book = one_file("abc\n");
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let grid = Grid::new(model, &edits, &view);
        let state = view.begin_insert(&grid, true);
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("abc".to_owned()));

        let state = state.caret_to_edge(-1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(0));
        let state = state.insert_text("X");
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("Xabc".to_owned()));
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(1));

        let state = state.caret_to_edge(1).insert_text("Y");
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("XabcY".to_owned()));
    }

    #[test]
    fn the_caret_stops_at_both_ends_rather_than_running_off() {
        let book = one_file("ab\n");
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let grid = Grid::new(model, &edits, &view);
        let state = view.begin_insert(&grid, true).move_caret(1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(2));
        let state = state.delete_forward();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("ab".to_owned()));

        let state = state.caret_to_edge(-1).move_caret(-1);
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(0));
        let state = state.delete_back();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("ab".to_owned()));
    }

    #[test]
    fn ctrl_w_takes_back_a_word_and_ctrl_u_the_whole_of_it() {
        let book = type_text(one_file("a\n"), "one two three");
        let state = book.active_view().delete_word_back();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("one two ".to_owned()));
        let state = state.delete_word_back();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some("one ".to_owned()));

        let state = state.clear_input();
        assert_eq!(state.input.as_ref().map(|i| i.text.clone()), Some(String::new()));
        assert_eq!(state.input.as_ref().map(|i| i.caret), Some(0));
    }

    #[test]
    fn clearing_a_range_that_reaches_past_the_row_only_touches_real_cells() {
        let book = one_file("a,b\n");
        let view = book.active_view();
        let edits = book.active_edits();
        let model = book.active_model().expect("loaded");
        let grid = Grid::new(model, &edits, &view);
        let state = view.clone().select_range(
            &grid,
            CellRange { first_row: 0, last_row: 0, first_col: 0, last_col: 1 },
        );
        assert_eq!(state.clear_edits(&grid).len(), 2);
    }
}
