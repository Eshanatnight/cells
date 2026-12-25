//! The interactive viewer: the event loop, and what each key means.
//!
//! ratatui does not own the loop the way FTXUI's `ScreenInteractive` did, so
//! the loop is written here and reads as what it always was — a fold. Each turn
//! takes the state and an event and returns the next state.

use std::io::{self, Write};

use anyhow::Result;
use cells_core::edit::CellEdit;
use cells_core::document::stat_file;
use cells_core::theme::Theme;
use cells_core::types::{CellAddress, format_byte_size, trim_ascii};
use cells_core::view::{CellInput, CellRange, Grid, PromptKind, Selection, Totals, ViewState};
use cells_core::workbook::Workbook;
use cells_parquet::{
    WINDOW_ROWS, decode_window, file_byte_size, find_in_file, load_any_model,
    measure_range, with_window, write_model_as,
};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use crossterm::{execute, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::render::{HitMap, compute_viewport, render_frame};

/// Where in the sheet the viewer opens.
///
/// It positions the file it lands on, which is the first one named.
#[derive(Debug, Clone, Default)]
pub(crate) struct StartUp {
    pub(crate) section: usize,
    /// An address or a range, as typed at the `g` prompt.
    pub(crate) select: String,
}

/// The whole application state: the open files and where the reader is in each.
///
/// Reading a file when its tab is first visited, decoding the rows a lazy sheet
/// is about to draw, and writing one on `:w` are the only I/O the loop does.
/// Nothing else is remembered between frames.
#[derive(Debug, Clone, Default)]
pub(crate) struct App {
    pub(crate) book: Workbook,
    pub(crate) hits: HitMap,
    pub(crate) quit: bool,
    /// What the selected block adds up to, and everything that decides the
    /// answer.
    pub(crate) measured: Option<Measured>,
    /// Where the cursor stood when `/` opened, so `Esc` or backspacing empty
    /// restores the view instead of leaving a preview jump behind.
    pub(crate) search_origin: Option<Selection>,
}

/// A selection's totals, and the state they were measured against.
///
/// The status bar shows these on every frame, and Ctrl-A selects every cell in
/// the sheet — measuring them per frame is a hundred and seventy million
/// `parse_number` calls between keystrokes. Carried through the fold like the
/// decoded window instead, and keyed on everything that can change the answer
/// so it cannot go stale: which sheet, which block, and where that sheet's
/// history stands.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measured {
    sheet: usize,
    range: CellRange,
    position: usize,
    pub(crate) totals: Option<Totals>,
}

/// The document rows a frame is about to read.
///
/// Everything the renderer draws, plus wherever the cursor is: after a jump the
/// cursor can be settled somewhere the previous scroll never covered, and the
/// status bar shows the cell it sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowsInView {
    first: usize,
    last: usize,
}

fn rows_in_view(state: &ViewState, rows: usize) -> Option<RowsInView> {
    let last_row = rows.checked_sub(1)?;
    let page = usize::try_from(state.viewport.data_rows.max(1)).unwrap_or(1);
    let first = state.selection.row_scroll.min(state.selection.row);
    let drawn = state.selection.row_scroll.saturating_add(page).saturating_sub(1);
    Some(RowsInView {
        first: first.min(last_row),
        last: drawn.max(state.selection.row).min(last_row),
    })
}

impl App {
    /// The scroll is settled against the grid the current state implies, which
    /// after a file switch is a different grid entirely.
    fn settle(self) -> Self {
        let view = self.book.active_view();
        let edits = self.book.active_edits();
        let Some(model) = self.book.active_model() else { return self };
        let grid = Grid::new(model, &edits, &view);
        let settled = view.clamp_selection(&grid);
        Self { book: self.book.with_view(settled), ..self }
    }

    /// The single place state advances over the view of one file.
    fn commit(self, next: ViewState) -> Self {
        Self { book: self.book.with_view(next), ..self }.settle()
    }

    /// The same, for a transition that moved to another file.
    fn commit_book(self, next: Workbook) -> Self {
        Self { book: next, ..self }.settle()
    }

    /// Runs a transition against the grid the current state implies.
    fn step(self, transition: impl FnOnce(ViewState, &Grid<'_>) -> ViewState) -> Self {
        let view = self.book.active_view();
        let edits = self.book.active_edits();
        let Some(model) = self.book.active_model() else { return self };
        let grid = Grid::new(model, &edits, &view);
        let next = transition(view, &grid);
        self.commit(next)
    }

    /// The anchor rule applied against wherever the cursor was before the move.
    fn step_move(
        self,
        transition: impl FnOnce(ViewState, &Grid<'_>) -> ViewState,
        extend: bool,
    ) -> Self {
        let view = self.book.active_view();
        let before = view.selection;
        let edits = self.book.active_edits();
        let Some(model) = self.book.active_model() else { return self };
        let grid = Grid::new(model, &edits, &view);
        let next = transition(view, &grid).anchor_after_move(&before, extend);
        self.commit(next)
    }

    /// The layout decides how much room the grid has, and the scroll clamp
    /// needs that answer, so the viewport is measured and the scroll settled
    /// before anything is drawn.
    ///
    /// Which rows are about to be drawn is only known once that has happened,
    /// so the window is filled last.
    fn fit(self, width: u16, height: u16) -> Self {
        let mut next = self.book.active_view();
        let viewport = compute_viewport(&self.book, &next, width, height);
        let resized = next.viewport != viewport;
        next.viewport = viewport;
        let app = Self { book: self.book.with_view(next), ..self };
        // Avoid snapping a mouse-scrolled viewport back to the cursor unless
        // the terminal dimensions actually changed.
        let app = if resized { app.settle() } else { app };
        app.fill_window().measure_selection()
    }

    /// Totals the selected block, unless the answer already on hand is the one
    /// this block would give.
    ///
    /// A windowed sheet is totalled off the file rather than out of the window:
    /// Ctrl-A selects rows nobody has decoded, and adding up what happened to
    /// be resident would report the window as though it were the sheet.
    fn measure_selection(self) -> Self {
        let view = self.book.active_view();
        if !view.selection.has_range() {
            return Self { measured: None, ..self };
        }
        let sheet = self.book.active;
        let range = view.selection.selected_range();
        let position =
            self.book.sheets.get(sheet).map_or(0, |sheet| sheet.history.position);
        let fresh = |held: &Measured| {
            held.sheet == sheet && held.range == range && held.position == position
        };
        if self.measured.as_ref().is_some_and(fresh) {
            return self;
        }

        let edits = self.book.active_edits();
        let schema = self.book.sheets.get(sheet).and_then(|sheet| sheet.schema.clone());
        let Some(model) = self.book.active_model() else { return self };
        let held = || Grid::new(model, &edits, &view).measure_range(&range);
        let totals = schema
            .filter(|_| model.doc.columns().is_some())
            .map_or_else(held, |schema| {
                measure_range(model, &edits, &schema, &range).unwrap_or_else(|_| held())
            });
        Self { measured: Some(Measured { sheet, range, position, totals }), ..self }
    }

    /// Decodes the rows about to be drawn, if the sheet is not already holding
    /// them.
    ///
    /// This is the whole of the laziness, and it is a fold like everything
    /// else: state in, state out, with the decode at the edge where the I/O
    /// belongs. Nothing is remembered behind anyone's back — the window is
    /// replaced, and the state that comes back is what the frame draws from.
    ///
    /// A sheet whose rows all fit in one window never comes back through here
    /// after the first frame, so a small file costs nothing for being lazy.
    fn fill_window(self) -> Self {
        let view = self.book.active_view();
        let active = self.book.active;
        let Some(sheet) = self.book.sheets.get(active) else { return self };
        let (Some(model), Some(schema)) = (sheet.model.as_ref(), sheet.schema.as_ref())
        else {
            return self;
        };
        let Some(columns) = model.doc.columns() else { return self };

        let Some(wanted) = rows_in_view(&view, model.doc.row_count()) else {
            return self;
        };
        if columns.window.covers(wanted.first, wanted.last) {
            return self;
        }

        // Sized to hold what is wanted however tall the terminal is, and
        // started above it so that scrolling back a line does not refill.
        let span = wanted.last.saturating_sub(wanted.first).saturating_add(1);
        let rows = WINDOW_ROWS.max(span);
        let slack = rows.saturating_sub(span) / 2;
        let first = wanted.first.saturating_sub(slack).max(1);

        let path = model.doc.path.clone();
        match decode_window(&path, schema, first, rows) {
            Ok(window) => {
                let filled = with_window(model.clone(), window);
                let book = self.book.with_sheet_model(active, filled);
                Self { book, ..self }
            }
            Err(failure) => {
                let mut app = self;
                app.book.prompt.message = Some(format!("{failure:#}"));
                app
            }
        }
    }

    /// A file is parsed on arrival, and the switch is committed only once that
    /// has worked, so the active sheet always has a model and every frame has
    /// something to draw.
    ///
    /// A file that cannot be read leaves the reader where they were with the
    /// reason on the prompt line, and the next press tries again.
    fn switch_to(mut self, target: usize) -> Self {
        if target < self.book.sheets.len() && !self.book.sheet_loaded(target) {
            let path = self.book.sheets.get(target).map(|sheet| sheet.path.clone());
            let Some(path) = path else { return self };
            match load_any_model(&path, self.book.delimiter) {
                Ok(sheet) => {
                    self.book = self.book.put_sheet_model(target, sheet.model, sheet.schema);
                }
                Err(failure) => {
                    self.book.prompt.message = Some(format!("{failure:#}"));
                    return self;
                }
            }
        }
        let next = self.book.select_file(target);
        Self { book: Workbook::default(), ..self }.commit_book(next)
    }

    fn open_prompt(mut self, kind: PromptKind) -> Self {
        if kind == PromptKind::Search {
            self.search_origin = Some(self.book.active_view().selection);
            self.book.prompt.input = CellInput::from_text(self.book.search.clone());
        } else {
            self.search_origin = None;
            self.book.prompt.input = CellInput::default();
        }
        self.book.prompt.kind = kind;
        self.book.prompt.message = None;
        self
    }

    fn close_prompt(mut self) -> Self {
        self.book.prompt.kind = PromptKind::None;
        self.book.prompt.input = CellInput::default();
        self.search_origin = None;
        self
    }
}

/// A CSV write goes through the document's own bytes, which already hold every
/// edit, so there is nothing to serialize.
///
/// A Parquet write cannot: the bytes are text and the target is not, so the
/// table is rebuilt from the same cells. Which of the two happens is decided by
/// what the target is called, which is also what makes `:w out.parquet` the way
/// a CSV gets converted.
///
/// `path` empty means the file the sheet came from; naming another writes a
/// copy and leaves this buffer where it was, the way vim's `:w other` does.
fn save_active(app: App, path: &str, force: bool) -> (App, bool) {
    let mut app = app;
    let Some(sheet) = app.book.sheets.get(app.book.active) else { return (app, false) };
    if sheet.model.is_none() {
        return (app, false);
    }
    let same_file = path.is_empty() || path == sheet.path;
    let target = if same_file { sheet.path.clone() } else { path.to_owned() };
    let stamp = sheet.stamp;
    let schema = sheet.schema.clone();

    if !force && same_file && stamp.is_some() && stat_file(&target) != stamp {
        app.book.prompt.message =
            Some(format!("{target} has changed on disk; :w! overrides"));
        return (app, false);
    }
    if !force && !same_file && stat_file(&target).is_some() {
        app.book.prompt.message = Some(format!("{target} exists; :w! overrides"));
        return (app, false);
    }

    let compression = app.book.compression;
    let edits = app.book.active_edits();
    let Some(model) = app.book.active_model() else { return (app, false) };
    let source_len = model.doc.byte_size();
    if let Err(failure) = write_model_as(&target, model, &edits, schema.as_ref(), compression)
    {
        app.book.prompt.message = Some(format!("{failure:#}"));
        return (app, false);
    }

    if same_file {
        let fresh = stat_file(&target);
        app.book = app.book.mark_saved(fresh);
    }
    // Measured from the file rather than from the document, because for Parquet
    // the two are different numbers and the one worth reporting is what landed.
    let written = file_byte_size(&target).unwrap_or(source_len);
    app.book.prompt.message =
        Some(format!("{target} written, {}", format_byte_size(written)));
    (app, true)
}

fn try_quit(mut app: App, force: bool) -> App {
    let unsaved = app.book.dirty_paths();
    if !force && !unsaved.is_empty() {
        app.book.prompt.message = Some(match unsaved.as_slice() {
            [only] => format!("{only} has unsaved changes; :q! quits anyway"),
            many => format!("{} files have unsaved changes; :q! quits anyway", many.len()),
        });
        return app;
    }
    App { quit: true, ..app }
}

/// The command line knows what a viewer that can write needs and nothing more.
fn run_command(app: App, line: &str) -> App {
    let command = trim_ascii(line);
    if command.is_empty() {
        return app;
    }
    let (verb, rest) = command
        .split_once(' ')
        .map_or((command, ""), |(verb, rest)| (verb, trim_ascii(rest)));

    match verb {
        "q" | "q!" => try_quit(app, verb == "q!"),
        "w" | "w!" => save_active(app, rest, verb == "w!").0,
        "wq" | "wq!" | "x" => match save_active(app, rest, verb == "wq!") {
            (app, true) => try_quit(app, true),
            (app, false) => app,
        },
        other => {
            let mut app = app;
            app.book.prompt.message = Some(format!("not a command: {other}"));
            app
        }
    }
}

/// Search runs on every keystroke so the cursor tracks what is being typed,
/// which means it can only look at what the sheet is already holding.
///
/// On a windowed sheet that is the decoded rows. Enter settles it by reading
/// the file, so a preview that found nothing is not an answer — it is the
/// sheet saying it has not looked yet.
fn restore_search_origin(mut app: App) -> App {
    if let Some(origin) = app.search_origin {
        let mut view = app.book.active_view();
        view.selection = origin;
        app.book = app.book.with_view(view);
    }
    app
}

fn preview_search(mut app: App) -> App {
    app.book.search.clone_from(&app.book.prompt.input.text);
    if app.book.search.is_empty() {
        app.book.prompt.message = None;
        return restore_search_origin(app);
    }
    app.step(|state, grid| state.find_match(grid, 1, true))
}

/// A search that reads the file, for Enter, `n` and `N`.
///
/// A sheet holding all of its rows answers from them; one holding a window
/// streams past all of them, which costs a decode and finds what is there
/// rather than what happens to be resident.
fn run_search(app: App, direction: i32, include_current: bool) -> App {
    let needle = app.book.search.clone();
    if needle.is_empty() {
        return app;
    }
    let sheet = app.book.active;
    let schema = app.book.sheets.get(sheet).and_then(|sheet| sheet.schema.clone());
    let windowed = app
        .book
        .active_model()
        .is_some_and(|model| model.doc.columns().is_some());
    let Some(schema) = schema.filter(|_| windowed) else {
        return app.step(move |state, grid| {
            state.find_match(grid, direction, include_current)
        });
    };

    let selection = app.book.active_view().selection;
    let from = CellAddress { col: selection.col, row: selection.row };
    let edits = app.book.active_edits();
    let Some(model) = app.book.active_model() else { return app };
    let found =
        find_in_file(model, &edits, &schema, &needle, from, direction, include_current);

    let mut app = app;
    match found {
        Ok(Some(at)) => {
            app.book.prompt.message = None;
            app.step(move |state, grid| state.clear_range().set_cursor(grid, at.row, at.col))
        }
        Ok(None) => {
            app.book.prompt.message = Some(format!("no match for \"{needle}\""));
            app
        }
        Err(failure) => {
            app.book.prompt.message = Some(format!("{failure:#}"));
            app
        }
    }
}

fn handle_prompt_key(app: App, key: KeyEvent) -> App {
    let mut app = app;
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let edit_prompt = |app: &mut App, f: &dyn Fn(CellInput) -> CellInput| -> bool {
        let before = std::mem::take(&mut app.book.prompt.input);
        let unchanged = before.text.clone();
        let after = f(before);
        let changed = after.text != unchanged;
        app.book.prompt.input = after;
        changed
    };
    let mut changed = false;
    match key.code {
        KeyCode::Esc => {
            if app.book.prompt.kind == PromptKind::Search {
                app.book.search.clear();
                app.book.prompt.message = None;
                app = restore_search_origin(app);
            }
            return app.close_prompt();
        }
        KeyCode::Enter => {
            let kind = app.book.prompt.kind;
            let text = app.book.prompt.input.text.clone();
            let app = app.close_prompt();
            return match kind {
                PromptKind::Goto => app.step(|state, grid| state.goto_address(grid, &text)),
                PromptKind::Search => {
                    let mut app = app;
                    app.book.search = text;
                    run_search(app, 1, true)
                }
                PromptKind::Command => run_command(app, &text),
                PromptKind::None => app,
            };
        }
        KeyCode::Left => {
            let _ = edit_prompt(&mut app, &|input| input.move_caret(-1));
        }
        KeyCode::Right => {
            let _ = edit_prompt(&mut app, &|input| input.move_caret(1));
        }
        KeyCode::Home => {
            let _ = edit_prompt(&mut app, &|input| input.caret_to_edge(-1));
        }
        KeyCode::End => {
            let _ = edit_prompt(&mut app, &|input| input.caret_to_edge(1));
        }
        KeyCode::Backspace => {
            changed = edit_prompt(&mut app, &CellInput::delete_back);
        }
        KeyCode::Delete => {
            changed = edit_prompt(&mut app, &CellInput::delete_forward);
        }
        KeyCode::Char('w') if control => {
            changed = edit_prompt(&mut app, &CellInput::delete_word_back);
        }
        KeyCode::Char('u') if control => {
            changed = edit_prompt(&mut app, &CellInput::clear);
        }
        KeyCode::Char(character) if !control => {
            let text = character.to_string();
            changed = edit_prompt(&mut app, &|input| input.insert_text(&text));
        }
        _ => {}
    }
    if changed && app.book.prompt.kind == PromptKind::Search {
        return preview_search(app);
    }
    app
}

/// Committing writes what was typed and leaves insert mode.
///
/// Where the cursor goes afterwards is the caller's business, which is the only
/// way Esc, Enter and Tab differ from one another.
fn commit_input(app: App, row_delta: i32, col_delta: i32) -> App {
    let view = app.book.active_view();
    let typed = app.book.active_edits();
    let edits: Vec<CellEdit> = app
        .book
        .active_model()
        .map_or_else(Vec::new, |model| {
            view.pending_edits(&Grid::new(model, &typed, &view))
        });
    let book = app.book.with_view(view.end_insert()).commit_edits(edits);
    let app = App { book, ..app }.settle();
    if row_delta == 0 && col_delta == 0 {
        return app;
    }
    app.step(|state, grid| state.move_cursor(grid, row_delta, col_delta))
}

/// Insert mode owns every key: a cell holding `q` or `3` has to be typeable, so
/// nothing falls through to the bindings underneath.
fn handle_insert_key(app: App, key: KeyEvent) -> App {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => commit_input(app, 0, 0),
        KeyCode::Enter | KeyCode::Down => commit_input(app, 1, 0),
        KeyCode::Up => commit_input(app, -1, 0),
        KeyCode::Tab => commit_input(app, 0, 1),
        KeyCode::BackTab => commit_input(app, 0, -1),
        KeyCode::Left => app.step(|state, _| state.move_caret(-1)),
        KeyCode::Right => app.step(|state, _| state.move_caret(1)),
        KeyCode::Home => app.step(|state, _| state.caret_to_edge(-1)),
        KeyCode::End => app.step(|state, _| state.caret_to_edge(1)),
        KeyCode::Backspace => app.step(|state, _| state.delete_back()),
        KeyCode::Delete => app.step(|state, _| state.delete_forward()),
        KeyCode::Char('w') if control => app.step(|state, _| state.delete_word_back()),
        KeyCode::Char('u') if control => app.step(|state, _| state.clear_input()),
        KeyCode::Char(character) if !control => {
            let text = character.to_string();
            app.step(move |state, _| state.insert_text(&text))
        }
        _ => app,
    }
}

/// Plain arrows move, shift-arrows extend, and ctrl-shift-arrows run to the end
/// of the block.
///
/// crossterm reports the modifiers directly, so unlike FTXUI these need no raw
/// escape sequences — every terminal that reports modifiers at all gets the
/// shifted forms, and `v` remains the way to select where one does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArrowKind {
    Move,
    Extend,
    RunEdge,
}

const fn arrow_for(key: KeyEvent) -> Option<(i32, i32, ArrowKind)> {
    let (row, col) = match key.code {
        KeyCode::Up => (-1, 0),
        KeyCode::Down => (1, 0),
        KeyCode::Left => (0, -1),
        KeyCode::Right => (0, 1),
        _ => return None,
    };
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let kind = match (shift, control) {
        (true, true) => ArrowKind::RunEdge,
        (true, false) => ArrowKind::Extend,
        _ => ArrowKind::Move,
    };
    Some((row, col, kind))
}

fn handle_normal_key(app: App, key: KeyEvent) -> App {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let state = app.book.active_view();

    if key.code == KeyCode::Char('q') && !control {
        return try_quit(app, false);
    }
    if key.code == KeyCode::Esc {
        // Escape peels off one layer at a time rather than undoing everything
        // at once: the help overlay, then the selection, then the search, then
        // the message.
        let mut app = app;
        if state.toggles.help {
            app.book.toggles.help = false;
        } else if state.selection.anchor.is_some() {
            return app.step(|state, _| state.clear_range());
        } else if state.search.is_empty() {
            app.book.prompt.message = None;
        } else {
            app.book.search.clear();
        }
        return app;
    }

    if let Some((row, col, kind)) = arrow_for(key) {
        return match kind {
            ArrowKind::RunEdge => {
                app.step(move |state, grid| state.extend_to_run_edge(grid, row, col))
            }
            ArrowKind::Extend | ArrowKind::Move => app.step_move(
                move |state, grid| state.move_cursor(grid, row, col),
                kind == ArrowKind::Extend,
            ),
        };
    }
    if let KeyCode::Char(digit @ '1'..='9') = key.code
        && !control
    {
        let index = usize::from(digit as u8 - b'1');
        return app.switch_to(index);
    }

    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Char('k') => app.step_move(|s, g| s.move_cursor(g, -1, 0), false),
        KeyCode::Char('j') => app.step_move(|s, g| s.move_cursor(g, 1, 0), false),
        KeyCode::Char('h') => app.step_move(|s, g| s.move_cursor(g, 0, -1), false),
        KeyCode::Char('l') => app.step_move(|s, g| s.move_cursor(g, 0, 1), false),
        KeyCode::PageUp => app.step_move(|s, g| s.page_cursor(g, -1), shift),
        KeyCode::PageDown => app.step_move(|s, g| s.page_cursor(g, 1), shift),
        KeyCode::Home => app.step_move(|s, g| s.cursor_to_row_edge(g, -1), shift),
        KeyCode::End => app.step_move(|s, g| s.cursor_to_row_edge(g, 1), shift),
        KeyCode::Char('<') => app.step_move(|s, g| s.cursor_to_grid_edge(g, -1), false),
        KeyCode::Char('>') => app.step_move(|s, g| s.cursor_to_grid_edge(g, 1), false),
        KeyCode::Char('[') | KeyCode::BackTab => app.step(|s, g| s.step_section(g, -1)),
        KeyCode::Char(']') | KeyCode::Tab => app.step(|s, g| s.step_section(g, 1)),
        KeyCode::Char('{') => {
            let target = app.book.next_file(-1);
            app.switch_to(target)
        }
        KeyCode::Char('}') => {
            let target = app.book.next_file(1);
            app.switch_to(target)
        }
        KeyCode::Char('v') => app.step(|s, _| s.begin_visual()),
        KeyCode::Char('c') if !control => app.step(ViewState::select_column_in_section),
        KeyCode::Char('a') if control => app.step(ViewState::select_all),
        KeyCode::Char('n') => run_search(app, 1, false),
        KeyCode::Char('N') => run_search(app, -1, false),
        KeyCode::Char('i') => app.step(|s, g| s.begin_insert(g, true)),
        KeyCode::Char('R') => app.step(|s, g| s.begin_insert(g, false)),
        KeyCode::Char('x') => {
            let view = app.book.active_view();
            let typed = app.book.active_edits();
            let edits = app.book.active_model().map_or_else(Vec::new, |model| {
                view.clear_edits(&Grid::new(model, &typed, &view))
            });
            let book = app.book.commit_edits(edits);
            App { book, ..app }.settle()
        }
        KeyCode::Char('u') if !control => {
            let book = app.book.undo();
            App { book, ..app }.settle()
        }
        KeyCode::Char('r') if control => {
            let book = app.book.redo();
            App { book, ..app }.settle()
        }
        KeyCode::Char('g') => app.open_prompt(PromptKind::Goto),
        KeyCode::Char('/') => app.open_prompt(PromptKind::Search),
        KeyCode::Char(':') => app.open_prompt(PromptKind::Command),
        KeyCode::Char('H') => {
            let mut app = app;
            app.book.toggles.heatmap = !state.toggles.heatmap;
            app
        }
        KeyCode::Char('?') => {
            let mut app = app;
            app.book.toggles.help = !state.toggles.help;
            app
        }
        _ => app,
    }
}

fn scroll_viewport(mut app: App, delta: i32) -> App {
    let rows = app.book.active_model().map_or(0, |model| model.doc.row_count());
    let mut view = app.book.active_view();
    let page = usize::try_from(view.viewport.data_rows.max(1)).unwrap_or(1);
    let max_scroll = rows.saturating_sub(page);
    let moved = i64::try_from(view.selection.row_scroll).unwrap_or(0) + i64::from(delta);
    view.selection.row_scroll =
        usize::try_from(moved.max(0)).unwrap_or(0).min(max_scroll);
    app.book = app.book.with_view(view);
    app
}

fn handle_mouse(app: App, mouse: MouseEvent) -> App {
    match mouse.kind {
        MouseEventKind::ScrollUp => return scroll_viewport(app, -3),
        MouseEventKind::ScrollDown => return scroll_viewport(app, 3),
        MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {}
        _ => return app,
    }
    // A drag is just an extending move: the press already left the cursor on
    // the first cell, so the anchor rule picks it up as the fixed corner.
    let dragging = matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left));
    let tab_sheet = (!dragging && app.book.input.is_none() && app.hits.tab_y == Some(mouse.row))
        .then(|| {
            app.hits
                .tabs
                .iter()
                .find(|tab| mouse.column >= tab.x && mouse.column < tab.x + tab.width)
                .map(|tab| tab.sheet)
        })
        .flatten();
    if let Some(sheet) = tab_sheet {
        return app.switch_to(sheet);
    }

    let on_header_row = mouse.row + 1 == app.hits.first_data_y;
    let in_gutter = mouse.column < app.hits.gutter_width;
    if !dragging && on_header_row && in_gutter {
        return app.step(ViewState::select_all);
    }

    let offset = i32::from(mouse.row) - i32::from(app.hits.first_data_y);
    let row = app.hits.first_row + usize::try_from(offset.max(0)).unwrap_or(0);
    let on_data =
        offset >= 0 && offset < i32::from(app.hits.data_rows) && row < app.hits.row_count;

    if !dragging && in_gutter {
        // The row numbers.
        if on_data {
            return app.step(move |state, grid| state.select_row(grid, row));
        }
        return app;
    }

    let Some(col) = app
        .hits
        .columns
        .iter()
        .find(|column| mouse.column >= column.x && mouse.column < column.x + column.width)
        .map(|column| column.col)
    else {
        return app;
    };
    if !dragging && on_header_row {
        // The column letters.
        return app.step(move |state, grid| state.select_column(grid, col));
    }
    if !on_data {
        return app;
    }
    let extend = dragging || mouse.modifiers.contains(KeyModifiers::SHIFT);
    app.step_move(move |state, grid| state.set_cursor(grid, row, col), extend)
}

fn handle_paste(mut app: App, text: &str) -> App {
    if app.book.input.is_some() {
        let owned = text.to_owned();
        return app.step(move |state, _| state.insert_text(&owned));
    }
    if app.book.prompt.kind == PromptKind::None {
        return app;
    }
    let cleaned: String = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    if cleaned.is_empty() {
        return app;
    }
    let before = std::mem::take(&mut app.book.prompt.input);
    app.book.prompt.input = before.insert_text(&cleaned);
    if app.book.prompt.kind == PromptKind::Search {
        return preview_search(app);
    }
    app
}

/// One turn of the fold: the state and an event in, the next state out.
pub(crate) fn update(app: App, event: &Event) -> App {
    match event {
        Event::Mouse(mouse) => handle_mouse(app, *mouse),
        Event::Paste(text) => handle_paste(app, text),
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            if app.book.input.is_some() {
                handle_insert_key(app, *key)
            } else if app.book.prompt.kind == PromptKind::None {
                handle_normal_key(app, *key)
            } else {
                handle_prompt_key(app, *key)
            }
        }
        _ => app,
    }
}

pub(crate) fn open_app(book: Workbook, start: &StartUp) -> App {
    let app = App { book, ..App::default() };
    let app = if start.section == 0 {
        app
    } else {
        let section = start.section;
        app.step(move |state, grid| state.select_section(grid, section))
    };
    if start.select.is_empty() {
        return app;
    }
    let select = start.select.clone();
    app.step(move |state, grid| state.goto_address(grid, &select))
}

/// One SGR sequence for a cell's style, or nothing when it needs no colour.
fn escape_for(style: Style) -> String {
    let code = |channel: u8, color: Color| -> String {
        match color {
            Color::Rgb(r, g, b) => format!("{channel};2;{r};{g};{b}"),
            Color::Indexed(index) => format!("{channel};5;{index}"),
            // 39 and 49 are "back to the terminal's own".
            _ => format!("{}", channel + 1),
        }
    };
    let mut parts = vec!["0".to_owned()];
    if style.fg.is_some_and(|fg| fg != Color::Reset) {
        parts.push(code(38, style.fg.unwrap_or(Color::Reset)));
    }
    if style.bg.is_some_and(|bg| bg != Color::Reset) {
        parts.push(code(48, style.bg.unwrap_or(Color::Reset)));
    }
    if style.add_modifier.contains(Modifier::BOLD) {
        parts.push("1".to_owned());
    }
    if parts.len() == 1 {
        return String::new();
    }
    format!("\u{1b}[{}m", parts.join(";"))
}

/// Draws one frame at a fixed size and returns it as terminal text.
///
/// Lets the layout be checked, scripted or captured for documentation without
/// an interactive terminal attached. The buffer is serialised straight to lines
/// rather than driven through a backend, because a backend emits the cursor
/// moves that redraw a screen and what is wanted here is the screen itself.
pub(crate) fn render_snapshot(
    book: Workbook,
    theme: &Theme,
    start: &StartUp,
    width: u16,
    height: u16,
) -> Vec<u8> {
    let app = open_app(book, start).fit(width, height);
    let area = Rect { x: 0, y: 0, width, height };
    let mut buffer = Buffer::empty(area);
    let totals = app.measured.as_ref().and_then(|measured| measured.totals.as_ref());
    let _ = render_frame(
        &mut buffer,
        area,
        &app.book,
        &app.book.active_view(),
        theme,
        totals,
    );

    let mut out = String::new();
    for y in area.top()..area.bottom() {
        // Starting from the default means a plain frame carries no escapes at
        // all, and a style that needs none still has to say so, or the bold on
        // the cursor cell runs to the end of the line.
        let mut active = Style::default();
        for x in area.left()..area.right() {
            let Some(cell) = buffer.cell((x, y)) else { continue };
            let style = cell.style();
            if style != active {
                let sequence = escape_for(style);
                out.push_str(if sequence.is_empty() { "\u{1b}[0m" } else { &sequence });
                active = style;
            }
            out.push_str(cell.symbol());
        }
        if active != Style::default() {
            out.push_str("\u{1b}[0m");
        }
        out.push('\n');
    }
    out.into_bytes()
}

/// Restores terminal state on normal exit, early error return, or unwind.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            terminal::EnterAlternateScreen,
            event::EnableMouseCapture,
            event::EnableBracketedPaste
        )?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            event::DisableBracketedPaste,
            event::DisableMouseCapture,
            terminal::LeaveAlternateScreen
        );
        let _ = stdout.flush();
        let _ = terminal::disable_raw_mode();
    }
}

/// Runs the interactive viewer until the user quits.
///
/// The delimiter a tab is parsed with rides on the workbook, because a tab is
/// parsed when it is first visited and again after every edit.
pub(crate) fn run_app(book: Workbook, theme: &Theme, start: &StartUp) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    event_loop(book, theme, start, CrosstermBackend::new(io::stdout()))
}

fn event_loop<W: Write>(
    book: Workbook,
    theme: &Theme,
    start: &StartUp,
    backend: CrosstermBackend<W>,
) -> Result<()> {
    let mut terminal = Terminal::new(backend)?;
    let mut app = open_app(book, start);

    while !app.quit {
        let size = terminal.size()?;
        app = app.fit(size.width, size.height);

        let mut hits = HitMap::default();
        let totals = app.measured.as_ref().and_then(|measured| measured.totals);
        let _ = terminal.draw(|frame| {
            let area = frame.area();
            hits = render_frame(
                frame.buffer_mut(),
                area,
                &app.book,
                &app.book.active_view(),
                theme,
                totals.as_ref(),
            );
        })?;
        app.hits = hits;

        // The fold: state and one event in, the next state out.
        app = update(app, &event::read()?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use cells_core::edit::Edits;
    use cells_core::model::model_from_bytes;
    use cells_core::schema::Compression;
    use cells_core::workbook::make_workbook;

    /// A Parquet file with several windows' worth of rows, whose first column
    /// counts them so a row can be told from its neighbour.
    fn windowed_file(name: &str, rows: usize) -> String {
        let path =
            std::env::temp_dir().join(name).to_string_lossy().into_owned();
        let mut text = String::from("n,label\n");
        for row in 0..rows {
            let _ = writeln!(text, "{row},row-{row}");
        }
        let model = model_from_bytes(text.into_bytes(), b',', path.clone());
        write_model_as(&path, &model, &Edits::default(), None, Compression::Snappy)
            .expect("the fixture writes");
        path
    }

    fn opened(path: &str) -> App {
        let sheet = load_any_model(path, b',').expect("the file opens");
        let book =
            make_workbook(vec![path.to_owned()]).put_sheet_model(0, sheet.model, sheet.schema);
        App { book, ..App::default() }
    }

    /// Every row the next frame will draw, paired with the document row it is,
    /// read the way the renderer reads them.
    fn drawn(app: &App) -> Vec<(usize, String)> {
        let view = app.book.active_view();
        let edits = app.book.active_edits();
        let model = app.book.active_model().expect("the active sheet is loaded");
        let rows = rows_in_view(&view, model.doc.row_count()).expect("a sheet with rows");
        let grid = Grid::new(model, &edits, &view);
        (rows.first..=rows.last).map(|row| (row, grid.cell(row, 0).to_owned())).collect()
    }

    /// What the first column of that document row was written as: `n` on the
    /// header, and the count on every row under it.
    fn expected(row: usize) -> String {
        if row == 0 { "n".to_owned() } else { (row - 1).to_string() }
    }

    fn check_frame(app: &App, what: &str) {
        let rows = drawn(app);
        assert!(!rows.is_empty(), "{what}: the frame drew nothing");
        for (row, value) in rows {
            // A row outside the window reads empty, so an empty cell here is
            // the frame drawing something it never decoded — and a wrong one is
            // worse still.
            assert_eq!(value, expected(row), "{what}: document row {row}");
        }
    }

    fn window_start(app: &App) -> usize {
        app.book
            .active_model()
            .and_then(|model| model.doc.columns())
            .map_or(0, |columns| columns.window.first_row)
    }

    #[test]
    fn the_window_follows_the_cursor_and_no_frame_ever_draws_past_it() {
        let path = windowed_file("cells-app-window.parquet", WINDOW_ROWS * 8);
        let app = opened(&path).fit(120, 40);

        check_frame(&app, "at open");
        assert_eq!(window_start(&app), 1);

        // Far past the resident window, then back, then to either end.
        for address in ["A3000", "A200", "A4096", "A1", "A2048"] {
            let moved = app
                .clone()
                .step(|state, grid| state.goto_address(grid, address))
                .fit(120, 40);
            check_frame(&moved, address);
        }

        let moved = app.step(|state, grid| state.goto_address(grid, "A3000")).fit(120, 40);
        assert_ne!(window_start(&moved), 1, "the window never moved");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_totals_cover_the_whole_block_and_are_measured_once_per_change() {
        let rows = WINDOW_ROWS * 3;
        // The total below is written out rather than recomputed, so the test
        // says what it expects rather than restating the code.
        assert_eq!(rows, 1536);
        let path = windowed_file("cells-app-totals.parquet", rows);
        let app = opened(&path).fit(120, 40);

        // Every cell in the sheet, most of which no window has ever held.
        let selected = app.step(ViewState::select_all).fit(120, 40);
        let totals = selected
            .measured
            .as_ref()
            .and_then(|measured| measured.totals)
            .expect("the block holds numbers");
        assert_eq!(totals.count, 1536);
        assert!((totals.sum - 1_178_880.0).abs() < 1e-9, "{}", totals.sum);

        // Measured against the block, so the next frame reuses it rather than
        // streaming the file again.
        let redrawn = selected.clone().fit(120, 40);
        assert_eq!(redrawn.measured, selected.measured);

        // Dropping the selection drops the answer with it.
        let cleared = selected.step(|state, _| state.clear_range()).fit(120, 40);
        assert_eq!(cleared.measured, None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_search_finds_what_is_in_the_file_rather_than_what_is_resident() {
        let path = windowed_file("cells-app-search.parquet", WINDOW_ROWS * 3);
        let mut app = opened(&path).fit(120, 40);
        app.book.search = "row-1500".to_owned();

        // While typing, only what the sheet holds is searched, so a value this
        // far down is not found yet and the cursor stays put.
        let previewed = preview_search(app.clone());
        assert_eq!(previewed.book.active_view().selection.row, 0);

        // Enter reads the file.
        let found = run_search(app, 1, true).fit(120, 40);
        assert_eq!(found.book.active_view().selection.row, 1501);
        assert_eq!(found.book.active_view().selection.col, 1);
        assert_eq!(found.book.prompt.message, None);
        // And the frame that follows has the rows it needs.
        check_frame(&found, "after a search");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_sheet_that_fits_in_one_window_never_refills() {
        let path = windowed_file("cells-app-small.parquet", 20);
        let app = opened(&path).fit(120, 40);
        assert_eq!(window_start(&app), 1);

        let moved = app.step(|state, grid| state.goto_address(grid, "A21")).fit(120, 40);
        assert_eq!(window_start(&moved), 1);
        // The header and all twenty rows, every one of them resident.
        assert_eq!(drawn(&moved).len(), 21);
        check_frame(&moved, "the whole sheet");

        let _ = std::fs::remove_file(&path);
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn key_mod(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn press(mut app: App, events: &[Event]) -> App {
        for event in events {
            app = update(app, event);
        }
        app
    }

    fn csv_app(files: &[(&str, &str)]) -> App {
        let paths: Vec<String> = files.iter().map(|&(path, _)| path.to_owned()).collect();
        let mut book = make_workbook(paths);
        for (index, &(path, csv)) in files.iter().enumerate() {
            let model = model_from_bytes(csv.as_bytes().to_vec(), b',', path.to_owned());
            book = book.put_sheet_model(index, model, None);
        }
        App { book, ..App::default() }.fit(100, 30)
    }

    #[test]
    fn normal_mode_navigation_selection_and_tab_switching() {
        let app = csv_app(&[
            ("one.csv", "a,b,c\n1,2,3\n4,5,6\n"),
            ("two.csv", "x,y\n7,8\n"),
        ]);

        // j/l/k/h and arrows
        let app = press(
            app,
            &[
                key(KeyCode::Char('j')),
                key(KeyCode::Char('l')),
                key(KeyCode::Right),
                key(KeyCode::Up),
            ],
        );
        assert_eq!(app.book.active_view().selection.row, 0);
        assert_eq!(app.book.active_view().selection.col, 2);

        // Home/End and </>
        let app = press(app, &[key(KeyCode::Home), key(KeyCode::Char('>'))]);
        assert_eq!(app.book.active_view().selection.row, 2);
        assert_eq!(app.book.active_view().selection.col, 2);

        let app = press(app, &[key(KeyCode::Char('<'))]);
        assert_eq!(app.book.active_view().selection.row, 0);
        assert_eq!(app.book.active_view().selection.col, 0);

        // Shift+arrow extends range; plain move collapses it.
        let app = press(
            app,
            &[
                key_mod(KeyCode::Down, KeyModifiers::SHIFT),
                key_mod(KeyCode::Right, KeyModifiers::SHIFT),
            ],
        );
        assert!(app.book.active_view().selection.has_range());
        let range = app.book.active_view().selection.selected_range();
        assert_eq!((range.first_row, range.first_col, range.last_row, range.last_col), (0, 0, 1, 1));

        // Tab switching via } and 1..9
        let app = press(app, &[key(KeyCode::Char('}'))]);
        assert_eq!(app.book.active, 1);
        let app = press(app, &[key(KeyCode::Char('1'))]);
        assert_eq!(app.book.active, 0);
    }

    #[test]
    fn escape_peels_back_help_selection_search_and_message_in_order() {
        let mut app = csv_app(&[("a.csv", "a,b\n1,2\n3,4\n")]);
        app.book.toggles.help = true;
        app.book.search = "1".to_owned();
        app.book.prompt.message = Some("notice".to_owned());
        app = press(app, &[key_mod(KeyCode::Char('a'), KeyModifiers::CONTROL)]);
        assert!(app.book.active_view().selection.has_range());

        // 1st Esc closes help
        app = press(app, &[key(KeyCode::Esc)]);
        assert!(!app.book.toggles.help);
        assert!(app.book.active_view().selection.has_range());

        // 2nd Esc clears selection
        app = press(app, &[key(KeyCode::Esc)]);
        assert!(!app.book.active_view().selection.has_range());
        assert_eq!(app.book.search, "1");

        // 3rd Esc clears search
        app = press(app, &[key(KeyCode::Esc)]);
        assert_eq!(app.book.search, "");
        assert_eq!(app.book.prompt.message.as_deref(), Some("notice"));

        // 4th Esc clears prompt message
        app = press(app, &[key(KeyCode::Esc)]);
        assert_eq!(app.book.prompt.message, None);
    }

    #[test]
    fn insert_mode_editing_commit_clear_undo_and_redo() {
        let app = csv_app(&[("edit.csv", "k,v\nalpha,10\nbeta,20\n")]);

        // Move to B2 ("10"), enter insert mode ('i' keeps existing text), append "5", commit with Enter.
        let app = press(
            app,
            &[
                key(KeyCode::Down),
                key(KeyCode::Right),
                key(KeyCode::Char('i')),
                key(KeyCode::Char('5')),
                key(KeyCode::Enter),
            ],
        );
        // Enter commits and moves down one row to B3.
        assert_eq!(app.book.active_view().selection.row, 2);
        assert_eq!(app.book.active_view().selection.col, 1);
        assert_eq!(app.book.active_edits().get(1, 1), Some("105"));
        assert!(app.book.sheet_dirty(0));

        // Replace mode ('R') on B3 ("20"), type "99", move caret left, delete, commit with Esc.
        let app = press(
            app,
            &[
                key(KeyCode::Char('R')),
                key(KeyCode::Char('9')),
                key(KeyCode::Char('8')),
                key(KeyCode::Char('7')),
                key(KeyCode::Backspace),
                key(KeyCode::Esc),
            ],
        );
        assert_eq!(app.book.active_edits().get(2, 1), Some("98"));
        assert_eq!(app.book.active_view().selection.row, 2);

        // 'x' clears the cell.
        let app = press(app, &[key(KeyCode::Char('x'))]);
        assert_eq!(app.book.active_edits().get(2, 1), Some(""));

        // 'u' undoes the clear; Ctrl+R redoes it.
        let app = press(app, &[key(KeyCode::Char('u'))]);
        assert_eq!(app.book.active_edits().get(2, 1), Some("98"));
        let app = press(app, &[key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL)]);
        assert_eq!(app.book.active_edits().get(2, 1), Some(""));
    }

    #[test]
    fn prompts_handle_goto_search_and_commands_including_save_and_quit() {
        let path = std::env::temp_dir()
            .join("cells-app-cmd-test.csv")
            .to_string_lossy()
            .into_owned();
        let copy_path = std::env::temp_dir()
            .join("cells-app-cmd-copy.csv")
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_file(&copy_path);
        std::fs::write(&path, "name,score\nalice,10\nbob,20\n").expect("write temp csv");

        let app = opened(&path).fit(100, 30);

        // Goto prompt: g -> B3 -> Enter
        let app = press(
            app,
            &[
                key(KeyCode::Char('g')),
                key(KeyCode::Char('B')),
                key(KeyCode::Char('3')),
                key(KeyCode::Enter),
            ],
        );
        assert_eq!(app.book.active_view().selection.row, 2);
        assert_eq!(app.book.active_view().selection.col, 1);

        // Search prompt: / -> alice -> Enter
        let app = press(
            app,
            &[
                key(KeyCode::Char('/')),
                key(KeyCode::Char('a')),
                key(KeyCode::Char('l')),
                key(KeyCode::Char('i')),
                key(KeyCode::Char('c')),
                key(KeyCode::Char('e')),
                key(KeyCode::Enter),
            ],
        );
        assert_eq!(app.book.active_view().selection.row, 1);
        assert_eq!(app.book.active_view().selection.col, 0);

        // Edit a cell so buffer is dirty; plain 'q' is refused.
        let app = press(app, &[key(KeyCode::Char('x')), key(KeyCode::Char('q'))]);
        assert!(!app.quit);
        assert!(
            app.book
                .prompt
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("unsaved changes"))
        );

        // Unknown command reports an error.
        let app = run_command(app, "bogus");
        assert_eq!(app.book.prompt.message.as_deref(), Some("not a command: bogus"));

        // Control chars don't leak into prompt text; caret movement & Ctrl+W work.
        let app = press(
            app,
            &[
                key(KeyCode::Char(':')),
                key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL),
                key(KeyCode::Char('w')),
                key(KeyCode::Char(' ')),
                key(KeyCode::Char('f')),
                key(KeyCode::Char('o')),
                key(KeyCode::Char('o')),
                key(KeyCode::Left),
                key(KeyCode::Char('x')),
                key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL),
                key(KeyCode::Esc),
            ],
        );
        assert_eq!(app.book.prompt.kind, PromptKind::None);
        assert_eq!(app.book.prompt.input.text, "");

        // `:w <copy_path>` writes a new file; repeating without `!` refuses overwrite.
        let app = run_command(app, &format!("w {copy_path}"));
        assert!(std::path::Path::new(&copy_path).exists());
        let app = run_command(app, &format!("w {copy_path}"));
        assert!(
            app.book
                .prompt
                .message
                .as_deref()
                .is_some_and(|msg| msg.contains("exists; :w! overrides"))
        );

        // `:wq` saves in place and sets quit = true.
        let app = run_command(app, "wq");
        assert!(app.quit);
        assert!(!app.book.sheet_dirty(0));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&copy_path);
    }

    #[test]
    fn search_esc_and_backspacing_empty_restore_origin_and_clear_message() {
        let app = csv_app(&[("s.csv", "a,b\nfoo,1\nbar,2\nbaz,3\n")]);
        assert_eq!(app.book.active_view().selection.row, 0);

        // Type "baz" (jumps preview to row 3), then Esc restores row 0.
        let app = press(
            app,
            &[
                key(KeyCode::Char('/')),
                key(KeyCode::Char('b')),
                key(KeyCode::Char('a')),
                key(KeyCode::Char('z')),
            ],
        );
        assert_eq!(app.book.active_view().selection.row, 3);
        let app = press(app, &[key(KeyCode::Esc)]);
        assert_eq!(app.book.active_view().selection.row, 0);
        assert_eq!(app.book.search, "");
        assert_eq!(app.book.prompt.message, None);

        // Type "zzz" (shows no match), backspace to empty clears message and restores.
        let app = press(
            app,
            &[
                key(KeyCode::Char('/')),
                key(KeyCode::Char('z')),
                key(KeyCode::Char('z')),
                key(KeyCode::Char('z')),
            ],
        );
        assert!(app.book.prompt.message.is_some());
        let app = press(
            app,
            &[key(KeyCode::Backspace), key(KeyCode::Backspace), key(KeyCode::Backspace)],
        );
        assert_eq!(app.book.prompt.message, None);
        assert_eq!(app.book.active_view().selection.row, 0);
    }

    #[test]
    fn mouse_clicks_gutter_headers_cells_and_scrolls() {
        let mut app = csv_app(&[("mouse.csv", "a,b\n1,2\n3,4\n5,6\n7,8\n")]);
        let theme = cells_core::theme::default_theme(cells_core::theme::ColorSupport::None);
        let area = Rect { x: 0, y: 0, width: 80, height: 20 };
        let mut buf = Buffer::empty(area);
        app.hits = render_frame(&mut buf, area, &app.book, &app.book.active_view(), &theme, None);

        let col1_x = app.hits.columns[1].x;
        let data_y = app.hits.first_data_y;

        // Click on data cell (row 1, col 1)
        let app = update(
            app,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col1_x,
                row: data_y + 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(app.book.active_view().selection.row, 1);
        assert_eq!(app.book.active_view().selection.col, 1);

        // Click on gutter selects entire row 2.
        let app = update(
            app,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: data_y + 2,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(app.book.active_view().selection.has_range());
        let range = app.book.active_view().selection.selected_range();
        assert_eq!((range.first_row, range.last_row, range.first_col, range.last_col), (2, 2, 0, 1));

        // Click on column letter selects entire column 1.
        let app = update(
            app,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col1_x,
                row: data_y - 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        let range = app.book.active_view().selection.selected_range();
        assert_eq!((range.first_col, range.last_col), (1, 1));
    }

    #[test]
    fn mouse_wheel_preserves_selection_and_corner_tabs_work() {
        // Scroll down moves the viewport without collapsing an active selection.
        let mut app = csv_app(&[("scroll.csv", "a,b\n1,2\n3,4\n5,6\n7,8\n9,10\n11,12\n")]);
        app = app.fit(80, 6);
        let theme = cells_core::theme::default_theme(cells_core::theme::ColorSupport::None);
        let area = Rect { x: 0, y: 0, width: 80, height: 6 };
        let mut buf = Buffer::empty(area);
        app.hits = render_frame(&mut buf, area, &app.book, &app.book.active_view(), &theme, None);
        let app = app.step(|s, g| s.goto_address(g, "A1:B2"));
        let before_scroll = app.book.active_view().selection.row_scroll;
        let app = update(
            app,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
        )
        .fit(80, 6);
        assert!(app.book.active_view().selection.row_scroll > before_scroll);
        assert!(app.book.active_view().selection.has_range());

        // Clicking empty space below the last row is ignored.
        let short = csv_app(&[("short.csv", "a,b\n1,2\n")]);
        let mut short = short.fit(80, 12);
        let area = Rect { x: 0, y: 0, width: 80, height: 12 };
        let mut buf = Buffer::empty(area);
        short.hits =
            render_frame(&mut buf, area, &short.book, &short.book.active_view(), &theme, None);
        let below_x = short.hits.columns[0].x;
        let below_y = short.hits.first_data_y + 5;
        let short = update(
            short,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: below_x,
                row: below_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(short.book.active_view().selection.row, 0);

        // Clicking top-left corner selects all; clicking tab switches sheets.
        let mut tabbed = csv_app(&[("one.csv", "a,b\n1,2\n"), ("two.csv", "x,y\n3,4\n")]);
        tabbed.hits =
            render_frame(&mut buf, area, &tabbed.book, &tabbed.book.active_view(), &theme, None);
        let corner = update(
            tabbed.clone(),
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: tabbed.hits.first_data_y - 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(corner.book.active_view().selection.has_range());
        let second_tab = tabbed.hits.tabs[1];
        let switched = update(
            tabbed,
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: second_tab.x,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(switched.book.active, 1);
    }

    #[test]
    fn bracketed_paste_and_key_repeat_behave_safely() {
        let app = csv_app(&[("p.csv", "a,b\n1,2\n3,4\n5,6\n")]);

        // Paste in normal mode does not fire commands like `x` or `q`.
        let app = update(app, &Event::Paste("xq".to_owned()));
        assert!(!app.quit);
        assert_eq!(app.book.active_edits().get(0, 0), None);

        // Repeat moves the cursor just like Press.
        let repeat_down = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Down,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        let app = update(app, &repeat_down);
        assert_eq!(app.book.active_view().selection.row, 1);

        // Paste in insert mode inserts text into the cell.
        let app = press(app, &[key(KeyCode::Char('R'))]);
        let app = update(app, &Event::Paste("pasted".to_owned()));
        let app = press(app, &[key(KeyCode::Esc)]);
        assert_eq!(app.book.active_edits().get(1, 0), Some("pasted"));

        // Paste in prompt strips newlines and updates search preview.
        let app = press(app, &[key(KeyCode::Char('/'))]);
        let app = update(app, &Event::Paste("6\n".to_owned()));
        assert_eq!(app.book.prompt.input.text, "6");
        assert_eq!(app.book.active_view().selection.row, 3);
    }

    #[test]
    fn open_app_and_render_snapshot_respect_startup_and_color_mode() {
        let model = model_from_bytes(b"a,b\n10,20\n30,40\n".to_vec(), b',', "snap.csv".to_owned());
        let book = make_workbook(vec!["snap.csv".to_owned()]).put_sheet_model(0, model, None);
        let start = StartUp { section: 0, select: "A2:B3".to_owned() };

        let mono_theme =
            cells_core::theme::default_theme(cells_core::theme::ColorSupport::None);
        let mono_bytes = render_snapshot(book.clone(), &mono_theme, &start, 80, 12);
        let mono_text = String::from_utf8(mono_bytes).expect("valid utf8");
        assert!(!mono_text.contains("38;2;"));
        assert!(!mono_text.contains("48;2;"));
        assert!(!mono_text.contains("38;5;"));
        assert!(mono_text.contains("A2:B3"));
        assert!(mono_text.contains("sum 100"));

        let color_theme =
            cells_core::theme::default_theme(cells_core::theme::ColorSupport::TrueColor);
        let color_bytes = render_snapshot(book, &color_theme, &start, 80, 12);
        let color_text = String::from_utf8(color_bytes).expect("valid utf8");
        assert!(color_text.contains("38;2;"));
    }
}
