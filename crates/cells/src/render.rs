//! Drawing one frame, and the hit map that lets a click find its cell.
//!
//! ratatui gives a `Buffer` rather than a document tree, so the grid is painted
//! straight into it: a cell is a run of columns at a row, which is what the
//! layout was describing all along.

use std::borrow::Cow;
use std::fmt::Write as _;

use cells_core::model::Model;
use cells_core::section::SectionKind;
use cells_core::theme::{ColorSupport, Ink, Theme, heat_color};
use cells_core::types::{
    CellAddress, CellType, classify_cell, column_label, format_address,
    format_byte_size, format_fixed, format_significant, trim_ascii,
};
use cells_core::view::{CellInput, Grid, PromptKind, Totals, ViewState, Viewport};
use cells_core::workbook::Workbook;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr};

const RULE: &str = "\u{2502}";

/// Renders embedded newlines, tabs, and control characters visibly so
/// single-line grid rows and status bars never collapse them silently.
fn display_text(text: &str) -> Cow<'_, str> {
    if !text.bytes().any(|byte| byte < 0x20 || byte == 0x7F) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('\u{21b5}');
            }
            '\n' => out.push('\u{21b5}'),
            '\t' => out.push(' '),
            c if c.is_control() => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Terminal column width of `text`, matching how ratatui lays out cells.
fn cell_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Truncates to fit within `width` terminal columns, ending with an ellipsis
/// when text is cut.
fn truncate_cells(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if cell_width(text) <= width {
        return text.to_owned();
    }
    let limit = width - 1;
    let mut kept = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > limit {
            break;
        }
        kept.push(ch);
        used += ch_width;
    }
    kept.push('\u{2026}');
    kept
}

/// Pads on the right to `width` terminal columns, truncating when too wide.
fn fit_left_cells(text: &str, width: usize) -> String {
    let body = truncate_cells(text, width);
    let padding = width.saturating_sub(cell_width(&body));
    format!("{body}{}", " ".repeat(padding))
}

/// Pads on the left to `width` terminal columns, truncating when too wide.
fn fit_right_cells(text: &str, width: usize) -> String {
    let body = truncate_cells(text, width);
    let padding = width.saturating_sub(cell_width(&body));
    format!("{}{body}", " ".repeat(padding))
}

/// Where each column and row landed on screen this frame.
///
/// So a mouse click can be resolved back to a cell without the renderer and the
/// event handler having to re-derive the same layout independently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ColumnHit {
    pub(crate) x: u16,
    pub(crate) width: u16,
    pub(crate) col: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TabHit {
    pub(crate) x: u16,
    pub(crate) width: u16,
    pub(crate) sheet: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HitMap {
    pub(crate) columns: Vec<ColumnHit>,
    pub(crate) tabs: Vec<TabHit>,
    pub(crate) tab_y: Option<u16>,
    /// Clicking inside it selects the whole row.
    pub(crate) gutter_width: u16,
    /// Measured rather than assumed, because the tab strip moves the grid down
    /// a row as soon as a second file is open.
    pub(crate) first_data_y: u16,
    pub(crate) data_rows: u16,
    pub(crate) first_row: usize,
    pub(crate) row_count: usize,
}

/// How the chrome divides up the terminal.
///
/// Derived once per frame and shared by the viewport handshake and the layout
/// so the two can never disagree.
#[derive(Debug, Clone, Copy)]
struct Chrome {
    gutter_width: u16,
    grid_width: u16,
    data_rows: u16,
    first_data_y: u16,
    show_tabs: bool,
    show_prompt: bool,
    show_scrollbar: bool,
}

fn measure_chrome(book: &Workbook, state: &ViewState, width: u16, height: u16) -> Chrome {
    let rows = book.active_model().map_or(0, |model| model.doc.row_count());
    let digits = u16::try_from((rows + 1).to_string().len()).unwrap_or(3);
    let gutter_width = digits.max(3) + 1;
    // One file needs no strip to say which file it is, so a single-file screen
    // keeps every row it had before tabs existed.
    let show_tabs = book.sheets.len() > 1;
    let show_prompt =
        state.prompt.kind != PromptKind::None || state.prompt.message.is_some();

    // title, the tab strip when there is one, column letters, status, then
    // optionally the prompt.
    let reserved = 3 + u16::from(show_tabs) + u16::from(show_prompt);
    let data_rows = height.saturating_sub(reserved).max(1);
    let show_scrollbar = rows > usize::from(data_rows) && width > gutter_width + 9;
    let grid_width = width
        .saturating_sub(gutter_width)
        .saturating_sub(u16::from(show_scrollbar))
        .max(8);
    Chrome {
        gutter_width,
        grid_width,
        data_rows,
        first_data_y: if show_tabs { 3 } else { 2 },
        show_tabs,
        show_prompt,
        show_scrollbar,
    }
}

/// How much room the grid has once the chrome is subtracted.
///
/// Called before rendering so the scroll clamp and the layout agree on the same
/// viewport. Takes the whole workbook because how many files are open decides
/// whether the tab strip costs a row.
pub(crate) fn compute_viewport(
    book: &Workbook,
    state: &ViewState,
    width: u16,
    height: u16,
) -> Viewport {
    let chrome = measure_chrome(book, state, width, height);
    Viewport {
        data_rows: i32::from(chrome.data_rows),
        grid_width: i32::from(chrome.grid_width),
    }
}

const fn to_color(ink: Ink, support: ColorSupport) -> Color {
    match support {
        ColorSupport::None => Color::Reset,
        ColorSupport::Ansi16 => Color::Indexed(ink.ansi),
        ColorSupport::TrueColor => Color::Rgb(ink.r, ink.g, ink.b),
    }
}

/// Under `NO_COLOR` this collapses to the default style, so a single code path
/// renders the monochrome build too.
fn paint(theme: &Theme, fg: Ink, bg: Ink) -> Style {
    if theme.support == ColorSupport::None {
        return Style::default();
    }
    Style::default().fg(to_color(fg, theme.support)).bg(to_color(bg, theme.support))
}

fn fg_only(theme: &Theme, fg: Ink) -> Style {
    if theme.support == ColorSupport::None {
        return Style::default();
    }
    Style::default().fg(to_color(fg, theme.support))
}

/// Writes `text` at `x`, clipped to the line, and answers where it ended.
fn put(buf: &mut Buffer, area: Rect, x: u16, y: u16, text: &str, style: Style) -> u16 {
    let right = area.x.saturating_add(area.width);
    if x >= right || y >= area.y.saturating_add(area.height) {
        return x;
    }
    let room = right - x;
    let (used, _) = buf.set_stringn(x, y, text, usize::from(room), style);
    used
}

fn fill_line(buf: &mut Buffer, area: Rect, y: u16, style: Style) {
    if y < area.y.saturating_add(area.height) {
        buf.set_style(Rect { x: area.x, y, width: area.width, height: 1 }, style);
    }
}

/// A trailing colon is what makes `Profile Duration:` a key without needing to
/// know which block it came from.
fn looks_like_key(value: &str) -> bool {
    trim_ascii(value).ends_with(':')
}

fn foreground_for_cell(theme: &Theme, value: &str) -> Ink {
    match classify_cell(value) {
        CellType::Number => theme.number,
        CellType::Path => theme.path,
        CellType::Empty => theme.text_dim,
        CellType::Text if looks_like_key(value) => theme.key,
        CellType::Text => theme.text,
    }
}

/// Visual role of a document row, derived from the detected sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowRole {
    Data,
    Header,
    Banner,
}

fn row_role(model: &Model, row: usize) -> RowRole {
    let Some(section) = model.section_for_row(row) else {
        return RowRole::Data;
    };
    if section.header_row == Some(row) {
        RowRole::Header
    } else if section.kind == SectionKind::TitleOnly
        || (!section.title.is_empty() && row == section.first_row)
    {
        RowRole::Banner
    } else {
        RowRole::Data
    }
}

/// Which colours a data cell gets.
///
/// Precedence runs from the most specific signal to the least: the cursor, then
/// a search hit, then the selection, then header/banner emphasis, then the
/// heatmap, then the crosshair, then the zebra band.
struct CellPaint {
    background: Ink,
    foreground: Ink,
    bold: bool,
}

fn paint_cell(
    theme: &Theme,
    grid: &Grid<'_>,
    state: &ViewState,
    value: &str,
    row: usize,
    col: usize,
    role: RowRole,
) -> CellPaint {
    let foreground = foreground_for_cell(theme, value);

    if row == state.selection.row && col == state.selection.col {
        return CellPaint {
            background: theme.accent,
            foreground: theme.accent_text,
            bold: true,
        };
    }
    if grid.cell_matches_search(row, col, &state.search) {
        return CellPaint {
            background: theme.match_bg,
            foreground: theme.match_fg,
            bold: false,
        };
    }
    // Above the heat: at the moment you are selecting, what is included matters
    // more than how large it is, and Esc brings the heat straight back.
    if state.selection.has_range()
        && state.selection.selected_range().contains(row, col)
    {
        return CellPaint { background: theme.selection_bg, foreground, bold: false };
    }
    if role == RowRole::Header {
        return CellPaint {
            background: theme.header_bg,
            foreground: theme.header_fg,
            bold: true,
        };
    }
    if state.toggles.heatmap
        && let Some(heat) = grid.heat_fraction(row, col)
    {
        return CellPaint { background: heat_color(theme, heat), foreground, bold: false };
    }
    let background = if row == state.selection.row {
        theme.cursor_row_bg
    } else if col == state.selection.col {
        theme.cursor_col_bg
    } else if row % 2 == 1 {
        theme.zebra
    } else {
        theme.background
    };
    if role == RowRole::Banner {
        return CellPaint { background, foreground: theme.header_fg, bold: true };
    }
    CellPaint { background, foreground, bold: false }
}

/// The cell being typed into is the one place the grid shows something the
/// document does not hold yet.
///
/// Which is what makes typing visible where you are looking rather than only
/// along the bottom.
const fn being_typed(state: &ViewState, row: usize, col: usize) -> bool {
    state.input.is_some()
        && row == state.selection.row
        && col == state.selection.col
}

fn cell_text<'a>(grid: &Grid<'a>, state: &'a ViewState, row: usize, col: usize) -> &'a str {
    match state.input.as_ref() {
        Some(input) if being_typed(state, row, col) => &input.text,
        _ => grid.cell(row, col),
    }
}

/// The longest suffix fitting within `width` terminal columns, so a value
/// longer than its column can be shown from its far end.
fn tail_by_width(text: &str, width: usize) -> &str {
    let mut used = 0usize;
    let mut start = text.len();
    for (at, ch) in text.char_indices().rev() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > width {
            break;
        }
        used += ch_width;
        start = at;
    }
    text.get(start..).unwrap_or(text)
}

/// A value being typed scrolls under the caret rather than hiding it, so a
/// forty-character value stays readable in an eight-wide column.
fn typed_body(input: &CellInput, width: usize) -> String {
    let head = input.text.get(..input.caret.min(input.text.len())).unwrap_or_default();
    let head_shown = display_text(head);
    if cell_width(&head_shown) < width {
        return fit_left_cells(&display_text(&input.text), width);
    }
    fit_left_cells(tail_by_width(&head_shown, width), width)
}

/// The run of columns on screen, starting wherever the horizontal scroll left
/// off.
#[derive(Debug, Clone, Copy)]
struct ColumnWindow {
    first: usize,
    last: usize,
}

fn visible_columns(grid: &Grid<'_>, state: &ViewState) -> ColumnWindow {
    ColumnWindow {
        first: state.selection.col_scroll,
        last: grid.last_visible_column(&state.selection, state.viewport.grid_width),
    }
}

/// How far a cell is drawn: its own column, plus the empty ones its text runs on
/// over.
///
/// Only text runs on. A number belongs against the right edge of its own column,
/// and moving it would file it under the wrong letter. The run also stops short
/// of the cursor, because a banner covering the selected cell would hide the one
/// thing that has to stay visible.
#[derive(Debug, Clone, Copy)]
struct Spill {
    /// Total, including the rules it covers.
    width: usize,
    /// How many further columns it consumed.
    columns: usize,
}

fn measure_spill(
    grid: &Grid<'_>,
    state: &ViewState,
    window: ColumnWindow,
    row: usize,
    col: usize,
    value: &str,
) -> Spill {
    let mut spill = Spill { width: grid.column_width(col), columns: 0 };
    let wanted = cell_width(&display_text(value));
    if classify_cell(value) == CellType::Number || wanted <= spill.width {
        return spill;
    }
    let reach = grid.spill_columns(row, col).min(window.last.saturating_sub(col));
    let available = if row == state.selection.row && state.selection.col > col {
        reach.min(state.selection.col.saturating_sub(col + 1))
    } else {
        reach
    };

    while spill.columns < available && wanted > spill.width {
        spill.columns += 1;
        spill.width += grid.column_width(col + spill.columns) + 1;
    }
    spill
}

/// Everything a row painter reads, gathered so it takes an argument rather than
/// nine.
struct Sheet<'a> {
    theme: &'a Theme,
    grid: &'a Grid<'a>,
    state: &'a ViewState,
    window: ColumnWindow,
    chrome: Chrome,
}

fn draw_grid_row(buf: &mut Buffer, area: Rect, sheet: &Sheet<'_>, row: usize, y: u16) {
    let Sheet { theme, grid, state, window, chrome } = *sheet;
    let role = row_role(grid.model, row);
    let row_bg = if role == RowRole::Header { theme.header_bg } else { theme.background };
    fill_line(buf, area, y, paint(theme, theme.text, row_bg));

    let range = state.selection.selected_range();
    let active = row >= range.first_row && row <= range.last_row;
    let gutter_width = usize::from(chrome.gutter_width).max(1);
    let gutter = fit_right_cells(&format!("{} ", row + 1), gutter_width);
    let gutter_style = if active {
        paint(theme, theme.gutter_active_fg, theme.gutter_active_bg)
    } else {
        paint(theme, theme.gutter_fg, theme.surface)
    };
    let mut x = put(buf, area, area.x, y, &gutter, gutter_style);
    if chrome.gutter_width > 0 {
        let sep_x = area.x + chrome.gutter_width - 1;
        let sep_style = if active {
            paint(theme, theme.gutter_active_fg, theme.gutter_active_bg)
        } else {
            paint(theme, theme.rule, theme.surface)
        };
        let _ = put(buf, area, sep_x, y, RULE, sep_style);
    }

    let columns = grid.column_count();
    let mut col = window.first;
    while col <= window.last && col < columns {
        let value = cell_text(grid, state, row, col);
        let spill = measure_spill(grid, state, window, row, col, value);
        let cell = paint_cell(theme, grid, state, value, row, col, role);

        // A number right-aligns, but a number being typed would shuffle
        // sideways on every keystroke, so text under the caret stays left.
        let typing = being_typed(state, row, col);
        let numeric = !typing && classify_cell(value) == CellType::Number;
        let inner = spill.width.max(1);
        let body = match state.input.as_ref() {
            Some(input) if typing => typed_body(input, inner),
            _ if numeric => fit_right_cells(&display_text(value), inner),
            _ => fit_left_cells(&display_text(value), inner),
        };

        let mut style = paint(theme, cell.foreground, cell.background);
        if cell.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        let rule_x = x.saturating_add(u16::try_from(inner).unwrap_or(0));
        let _ = put(buf, area, x, y, &body, style);
        x = put(buf, area, rule_x, y, RULE, fg_only(theme, theme.rule));
        col += spill.columns + 1;
    }
}

fn draw_label_row(buf: &mut Buffer, area: Rect, sheet: &Sheet<'_>, y: u16) {
    let Sheet { theme, grid, state, window, chrome } = *sheet;
    fill_line(buf, area, y, paint(theme, theme.text, theme.surface));
    let columns = grid.column_count();
    let indicator_style = paint(theme, theme.accent, theme.surface).add_modifier(Modifier::BOLD);
    if window.first > 0 && chrome.gutter_width > 1 {
        let _ = put(buf, area, area.x, y, "\u{25c0}", indicator_style);
    }
    if chrome.gutter_width > 0 {
        let sep_x = area.x + chrome.gutter_width - 1;
        let _ = put(buf, area, sep_x, y, RULE, fg_only(theme, theme.rule));
    }
    let range = state.selection.selected_range();
    let mut x = area.x + chrome.gutter_width;
    for col in window.first..=window.last {
        if col >= columns {
            break;
        }
        let active = col >= range.first_col && col <= range.last_col;
        let style = if active {
            paint(theme, theme.gutter_active_fg, theme.gutter_active_bg)
        } else {
            paint(theme, theme.gutter_fg, theme.surface)
        };
        let inner = grid.column_width(col).max(1);
        let label = fit_left_cells(&column_label(col), inner);
        let rule_x = x.saturating_add(u16::try_from(inner).unwrap_or(0));
        let _ = put(buf, area, x, y, &label, style);
        x = put(buf, area, rule_x, y, RULE, fg_only(theme, theme.rule));
    }
    if window.last + 1 < columns && area.width > 0 {
        let right_edge = area.x + area.width - 1;
        let _ = put(buf, area, right_edge, y, "\u{25b6}", indicator_style);
    }
}

fn draw_scrollbar(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    chrome: Chrome,
    total_rows: usize,
    row_scroll: usize,
) {
    let track = usize::from(chrome.data_rows);
    if !chrome.show_scrollbar || track == 0 || total_rows <= track || area.width == 0 {
        return;
    }
    let thumb = (track.saturating_mul(track) / total_rows).clamp(1, track);
    let max_scroll = total_rows - track;
    let offset = (row_scroll.min(max_scroll).saturating_mul(track - thumb)) / max_scroll;
    let x = area.x + area.width - 1;
    let track_style = paint(theme, theme.rule, theme.background);
    let thumb_style = paint(theme, theme.text_dim, theme.background);
    for i in 0..track {
        let y = area.y + chrome.first_data_y + u16::try_from(i).unwrap_or(0);
        let in_thumb = i >= offset && i < offset + thumb;
        let (glyph, style) = if in_thumb {
            ("\u{2503}", thumb_style)
        } else {
            ("\u{2502}", track_style)
        };
        let _ = put(buf, area, x, y, glyph, style);
    }
}

/// What a path shortens to when the row it has to fit on is too narrow for the
/// whole of it.
fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn format_tag(model: &Model) -> Option<String> {
    if model.doc.columns().is_some() {
        return Some("parquet".to_owned());
    }
    match model.doc.delimiter {
        b',' => None,
        b'\t' => Some("TSV".to_owned()),
        other => Some(format!("delim '{}'", char::from(other))),
    }
}

/// Budgeted rather than clipped.
///
/// The grid shape is worth more than the middle of a long path, so the path
/// gives up its directories first and the file details drop out entirely before
/// anything is cut off the right edge.
fn draw_title_bar(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    model: &Model,
    grid: &Grid<'_>,
    dirty: bool,
    y: u16,
) {
    fill_line(buf, area, y, paint(theme, theme.text, theme.surface));
    let shape = format!(" {}\u{d7}{} ", grid.row_count(), grid.column_count());
    let tag = format_tag(model)
        .map_or_else(String::new, |name| format!("\u{b7} {name} "));
    let detail = format!(
        "{tag}\u{b7} {} \u{b7} {} section{} ",
        format_byte_size(model.doc.byte_size()),
        model.sections.len(),
        if model.sections.len() == 1 { "" } else { "s" }
    );

    let show_shape = usize::from(area.width) >= 7 + cell_width(&shape) + 4;
    let shape_width = if show_shape { cell_width(&shape) } else { 0 };
    let reserved = 7 + shape_width + usize::from(dirty) * 2;
    let mut name = if model.doc.path.is_empty() { "<stdin>" } else { &model.doc.path };
    let mut room = usize::from(area.width).saturating_sub(reserved).max(1);

    let mut show_detail = cell_width(name) + cell_width(&detail) + 2 <= room;
    if !show_detail {
        name = basename(name);
        show_detail = cell_width(name) + cell_width(&detail) + 2 <= room;
    }
    if show_detail {
        room = room.saturating_sub(cell_width(&detail));
    }

    let mut x = put(
        buf,
        area,
        area.x,
        y,
        " cells ",
        paint(theme, theme.accent_text, theme.accent).add_modifier(Modifier::BOLD),
    );
    x = put(
        buf,
        area,
        x,
        y,
        &format!(" {} ", truncate_cells(name, room.saturating_sub(2).max(1))),
        paint(theme, theme.text, theme.surface).add_modifier(Modifier::BOLD),
    );
    if dirty {
        x = put(
            buf,
            area,
            x,
            y,
            "+ ",
            paint(theme, theme.warn, theme.surface).add_modifier(Modifier::BOLD),
        );
    }
    if show_detail {
        let _ = put(buf, area, x, y, &detail, paint(theme, theme.text_dim, theme.surface));
    }
    if show_shape {
        let right = area
            .x
            .saturating_add(area.width)
            .saturating_sub(u16::try_from(shape_width).unwrap_or(0));
        if right >= x {
            let _ = put(
                buf,
                area,
                right,
                y,
                &shape,
                paint(theme, theme.text_dim, theme.surface),
            );
        }
    }
}

/// One entry per open file, numbered for the digit that jumps to it (1-9).
fn tab_labels(book: &Workbook, full: bool) -> Vec<String> {
    book.sheets
        .iter()
        .enumerate()
        .map(|(index, sheet)| {
            let name = if full { sheet.path.as_str() } else { basename(&sheet.path) };
            let dirty = if book.sheet_dirty(index) { " +" } else { "" };
            if index < 9 {
                format!(" {} {name}{dirty} ", index + 1)
            } else {
                format!(" {name}{dirty} ")
            }
        })
        .collect()
}

fn total_width(labels: &[String]) -> usize {
    let sep = labels.len().saturating_sub(1);
    labels.iter().map(|label| cell_width(label)).sum::<usize>() + sep
}

/// Which entries the strip can hold.
///
/// Surrendering in the same order the title bar does: whole paths, then
/// basenames, then a window grown outward from the active file, since the one
/// entry that has to be legible is the one you are reading.
struct TabWindow {
    labels: Vec<String>,
    first: usize,
    last: usize,
}

fn fit_tabs(book: &Workbook, width: u16) -> TabWindow {
    let count = book.sheets.len();
    let room = usize::from(width.max(1));
    let last = count.saturating_sub(1);

    let whole = tab_labels(book, true);
    if total_width(&whole) <= room {
        return TabWindow { labels: whole, first: 0, last };
    }
    let labels = tab_labels(book, false);
    if total_width(&labels) <= room {
        return TabWindow { labels, first: 0, last };
    }

    let mut first = book.active;
    let mut last = book.active;
    let width_of = |index: usize| labels.get(index).map_or(0, |l| cell_width(l));
    // Both ellipses are paid for up front, so widening can never cost more room
    // than the marker that says something was left out.
    let mut used = width_of(book.active) + 2;
    while first > 0 || last + 1 < count {
        let grow_right = last + 1 < count && used + 1 + width_of(last + 1) <= room;
        if grow_right {
            last += 1;
            used += 1 + width_of(last);
        }
        let grow_left = first > 0 && used + 1 + width_of(first - 1) <= room;
        if grow_left {
            first -= 1;
            used += 1 + width_of(first);
        }
        if !grow_right && !grow_left {
            break;
        }
    }
    TabWindow { labels, first, last }
}

fn draw_tab_strip(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    book: &Workbook,
    y: u16,
) -> Vec<TabHit> {
    fill_line(buf, area, y, paint(theme, theme.text, theme.surface));
    let window = fit_tabs(book, area.width);
    let dim = paint(theme, theme.text_dim, theme.surface);
    let sep = paint(theme, theme.rule, theme.surface);
    let mut tab_hits = Vec::new();

    let mut x = area.x;
    if window.first > 0 {
        x = put(buf, area, x, y, "\u{2026}", dim);
    }
    let single_tab = window.first == window.last;
    for index in window.first..=window.last {
        let Some(label) = window.labels.get(index) else { break };
        if index > window.first {
            x = put(buf, area, x, y, RULE, sep);
        }
        let style = if index == book.active {
            paint(theme, theme.accent_text, theme.accent).add_modifier(Modifier::BOLD)
        } else {
            dim
        };
        let start_x = x;
        if single_tab && cell_width(label) > usize::from(area.width) {
            let truncated = truncate_cells(label, usize::from(area.width));
            x = put(buf, area, x, y, &truncated, style);
        } else {
            x = put(buf, area, x, y, label, style);
        }
        tab_hits.push(TabHit { x: start_x, width: x.saturating_sub(start_x), sheet: index });
    }
    if window.last + 1 < book.sheets.len() {
        let _ = put(buf, area, x, y, "\u{2026}", dim);
    }
    tab_hits
}

/// The five numbers, widest form first.
///
/// Min and max are the first to go when the terminal cannot hold them, because
/// the count, the total and the average are what the selection was made to find
/// out.
fn totals_text(totals: &Totals, with_bounds: bool) -> String {
    let mut text = format!(
        "count {}   sum {}   avg {}",
        totals.count,
        format_fixed(totals.sum, totals.decimals),
        format_significant(totals.average(), 6)
    );
    if with_bounds {
        let _ = write!(
            text,
            "   min {}   max {}",
            format_fixed(totals.min, totals.decimals),
            format_fixed(totals.max, totals.decimals)
        );
    }
    text
}

/// Slices `input` around its caret so the block cursor always stays visible
/// inside `room` terminal columns.
fn caret_window(input: &CellInput, room: usize) -> (String, String) {
    let budget = room.saturating_sub(1);
    let caret = input.caret.min(input.text.len());
    let head = display_text(input.text.get(..caret).unwrap_or_default());
    let tail = display_text(input.text.get(caret..).unwrap_or_default());
    let shown_head = if cell_width(&head) <= budget {
        head.into_owned()
    } else {
        tail_by_width(&head, budget).to_owned()
    };
    let tail_room = budget.saturating_sub(cell_width(&shown_head));
    let shown_tail = truncate_cells(&tail, tail_room);
    (shown_head, shown_tail)
}

fn status_right(
    model: &Model,
    state: &ViewState,
    rows: usize,
    available: usize,
) -> String {
    let mut prefix = String::new();
    if !state.search.is_empty() {
        let _ = write!(prefix, "/{} ", truncate_cells(&state.search, 16));
    }
    if !state.toggles.heatmap {
        prefix.push_str("heat off ");
    }
    let line = if rows == 0 {
        String::new()
    } else {
        format!("L{} ", model.doc.line(state.selection.row))
    };
    let section = model.section_index_for_row(state.selection.row).map_or_else(
        String::new,
        |idx| format!("\u{a7}{}/{} ", idx + 1, model.sections.len()),
    );
    let candidates = [
        format!("{prefix}{line}{section}? help "),
        format!("{prefix}{line}{section}"),
        format!("{prefix}{line}"),
        prefix,
    ];
    candidates
        .into_iter()
        .find(|candidate| cell_width(candidate) <= available)
        .unwrap_or_default()
}

fn draw_status_bar(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    state: &ViewState,
    grid: &Grid<'_>,
    totals: Option<&Totals>,
    y: u16,
) {
    fill_line(buf, area, y, paint(theme, theme.text, theme.surface));
    let model = grid.model;
    let rows = grid.row_count();
    let range = state.selection.selected_range();
    let ranged = state.selection.has_range();
    let inserting = state.input.is_some();
    let visual = !inserting && state.selection.sticky;
    let current_cell =
        if rows == 0 { "" } else { grid.cell(state.selection.row, state.selection.col) };

    let address = if ranged {
        format!(
            "{}:{}",
            format_address(CellAddress { col: range.first_col, row: range.first_row }),
            format_address(CellAddress { col: range.last_col, row: range.last_row })
        )
    } else {
        format_address(CellAddress { col: state.selection.col, row: state.selection.row })
    };
    // The slot that names what the cursor is on doubles as the mode badge, so
    // insert and visual mode announce themselves without costing a row.
    let shape = if inserting {
        "-- INSERT --".to_owned()
    } else if visual {
        "-- VISUAL --".to_owned()
    } else if ranged {
        format!(
            "{}\u{d7}{}",
            range.last_row - range.first_row + 1,
            range.last_col - range.first_col + 1
        )
    } else {
        classify_cell(current_cell).name().to_owned()
    };

    let fixed_left = cell_width(&address) + cell_width(&shape) + 6;
    let right_budget = usize::from(area.width).saturating_sub(fixed_left);
    let right = status_right(model, state, rows, right_budget);
    let spent = fixed_left + cell_width(&right);
    let room = usize::from(area.width).saturating_sub(spent).max(1);

    // Measured once when the block changed rather than on every frame: the
    // block may be every cell in the file.
    let middle = if ranged {
        totals.map_or_else(
            || "no numbers selected".to_owned(),
            |totals| {
                let wide = totals_text(totals, true);
                if cell_width(&wide) > room { totals_text(totals, false) } else { wide }
            },
        )
    } else if rows == 0 {
        String::new()
    } else {
        // The full, untruncated value: the reason no column ever needs widening.
        display_text(current_cell).into_owned()
    };

    let mut x = put(
        buf,
        area,
        area.x,
        y,
        &format!(" {address} "),
        paint(theme, theme.accent_text, theme.accent).add_modifier(Modifier::BOLD),
    );
    let badge = if inserting || visual {
        paint(theme, theme.accent, theme.surface).add_modifier(Modifier::BOLD)
    } else {
        paint(theme, theme.text_faint, theme.surface)
    };
    x = put(buf, area, x, y, &format!(" {shape} "), badge);
    x = put(buf, area, x, y, RULE, fg_only(theme, theme.rule));

    let text = paint(theme, theme.text, theme.surface);
    if let Some(input) = state.input.as_ref() {
        // Keep the caret visible when typing a value wider than the status bar.
        let (head, tail) = caret_window(input, room);
        x = put(buf, area, x, y, &format!(" {head}"), text);
        x = put(buf, area, x, y, "\u{2588}", paint(theme, theme.accent, theme.surface));
        let _ = put(buf, area, x, y, &tail, text);
    } else {
        let style =
            if ranged { paint(theme, theme.header_fg, theme.surface) } else { text };
        let clipped = truncate_cells(&middle, room);
        let _ = put(buf, area, x, y, &format!(" {clipped}"), style);
    }

    if !right.is_empty() {
        let right_x = area
            .x
            .saturating_add(area.width)
            .saturating_sub(u16::try_from(cell_width(&right)).unwrap_or(0));
        let _ = put(buf, area, right_x, y, &right, paint(theme, theme.text_dim, theme.surface));
    }
}

fn draw_prompt_line(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    state: &ViewState,
    y: u16,
) {
    fill_line(buf, area, y, paint(theme, theme.text, theme.background));
    if state.prompt.kind == PromptKind::None {
        let message = state.prompt.message.as_deref().unwrap_or_default();
        let _ = put(
            buf,
            area,
            area.x,
            y,
            &format!(" {message}"),
            paint(theme, theme.warn, theme.background),
        );
        return;
    }
    let label = match state.prompt.kind {
        PromptKind::Goto => "goto",
        PromptKind::Search => "search",
        PromptKind::Command | PromptKind::None => ":",
    };
    let badge_style = paint(theme, theme.accent_text, theme.header_fg).add_modifier(Modifier::BOLD);
    let badge = if state.prompt.kind == PromptKind::Command {
        format!(" {label}")
    } else {
        format!(" {label} ")
    };
    let mut x = put(buf, area, area.x, y, &badge, badge_style);
    let text_room = usize::from(area.x.saturating_add(area.width).saturating_sub(x)).saturating_sub(1);
    let (head, tail) = caret_window(&state.prompt.input, text_room);
    let input_style = paint(theme, theme.text, theme.background);
    x = put(buf, area, x, y, &format!(" {head}"), input_style);
    x = put(buf, area, x, y, "\u{2588}", paint(theme, theme.accent, theme.background));
    let _ = put(buf, area, x, y, &tail, input_style);
}

const BINDINGS: [(&str, &str); 25] = [
    ("arrows / hjkl", "move cursor"),
    ("PgUp / PgDn", "page (+ Shift)"),
    ("Home / End", "row edge (+ Shift)"),
    ("< / >", "sheet start / end"),
    ("g", "goto C4 / C4:E9"),
    ("[ ] / Tab", "prev / next block"),
    ("{ / }", "prev / next file"),
    ("1 - 9", "jump to open file"),
    ("v", "visual select"),
    ("Shift+arrows", "extend selection"),
    ("Ctrl+Shift+\u{2191}\u{2193}", "extend to run edge"),
    ("c", "block column"),
    ("Ctrl+a", "select whole sheet"),
    ("/  n / N", "search / next / prev"),
    ("i", "edit cell (keep)"),
    ("R", "replace cell"),
    ("x", "clear cell(s)"),
    ("u / Ctrl+r", "undo / redo"),
    ("H", "toggle heatmap"),
    (":w :q :wq", "save / quit (! force)"),
    ("Esc", "help/sel/search/msg"),
    ("mouse click", "cell / row / col"),
    ("drag / wheel", "select / scroll"),
    ("?", "toggle help"),
    ("q", "quit"),
];

const NOTES: [&str; 4] = [
    "Text spills over empty cells; status shows full value or totals.",
    "Insert: Esc keep, Enter/Tab move, \u{2190}\u{2192}/Home/End, Ctrl+W, Ctrl+U.",
    "Saves leave untouched CSV bytes exactly as they were on disk.",
    "Press Esc or ? to close this help.",
];

fn draw_help(buf: &mut Buffer, area: Rect, theme: &Theme) {
    let two_col = area.width >= 76;
    let binding_rows = if two_col { BINDINGS.len().div_ceil(2) } else { BINDINGS.len() };
    // top border, title, spacer, bindings, spacer, notes, bottom border.
    let total_lines = binding_rows + NOTES.len() + 5;
    let inner_width = if two_col { 74usize } else { 42usize };
    let width = u16::try_from(inner_width + 2).unwrap_or(area.width).min(area.width);
    let height = u16::try_from(total_lines).unwrap_or(area.height).min(area.height);
    if width < 4 || height < 4 {
        return;
    }
    let box_area = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    let surface = paint(theme, theme.text, theme.surface);
    buf.set_style(box_area, surface);
    let border = paint(theme, theme.border, theme.surface);
    let horizontal = "\u{2500}".repeat(usize::from(width.saturating_sub(2)));
    let bottom = box_area.y + height - 1;
    let inner_right = box_area.x + width - 1;
    let inner_area = Rect {
        x: box_area.x + 1,
        y: box_area.y + 1,
        width: width.saturating_sub(2),
        height: height.saturating_sub(2),
    };
    let _ = put(buf, area, box_area.x, box_area.y, &format!("\u{256d}{horizontal}\u{256e}"), border);
    let _ = put(buf, area, box_area.x, bottom, &format!("\u{2570}{horizontal}\u{256f}"), border);
    for y in box_area.y + 1..bottom {
        let _ = put(buf, area, box_area.x, y, "\u{2502}", border);
        let _ = put(buf, area, inner_right, y, "\u{2502}", border);
    }

    let key_style = paint(theme, theme.header_fg, theme.surface).add_modifier(Modifier::BOLD);
    let left = inner_area.x + 1;
    let mut y = inner_area.y;
    if y >= bottom {
        return;
    }
    let _ = put(
        buf,
        inner_area,
        left,
        y,
        "Keys",
        paint(theme, theme.accent, theme.surface).add_modifier(Modifier::BOLD),
    );
    y += 2;

    let draw_binding = |buf: &mut Buffer, col_x: u16, row_y: u16, entry: (&str, &str)| {
        let x = put(buf, inner_area, col_x, row_y, &fit_left_cells(entry.0, 15), key_style);
        let _ = put(buf, inner_area, x, row_y, entry.1, surface);
    };

    if two_col {
        let right_col = left + 37;
        for row in 0..binding_rows {
            if y >= bottom {
                return;
            }
            if let Some(&entry) = BINDINGS.get(row) {
                draw_binding(buf, left, y, entry);
            }
            if let Some(&entry) = BINDINGS.get(row + binding_rows) {
                draw_binding(buf, right_col, y, entry);
            }
            y += 1;
        }
    } else {
        for &entry in &BINDINGS {
            if y >= bottom {
                return;
            }
            draw_binding(buf, left, y, entry);
            y += 1;
        }
    }

    y += 1;
    let note_style = paint(theme, theme.text_dim, theme.surface);
    for note in NOTES {
        if y >= bottom {
            return;
        }
        let _ = put(buf, inner_area, left, y, note, note_style);
        y += 1;
    }
}

/// Draws the whole frame and answers where everything landed.
pub(crate) fn render_frame(
    buf: &mut Buffer,
    area: Rect,
    book: &Workbook,
    state: &ViewState,
    theme: &Theme,
    totals: Option<&Totals>,
) -> HitMap {
    let Some(model) = book.active_model() else { return HitMap::default() };
    let chrome = measure_chrome(book, state, area.width, area.height);
    let edits = book.active_edits();
    let grid = Grid::new(model, &edits, state);
    let window = visible_columns(&grid, state);

    buf.set_style(area, paint(theme, theme.text, theme.background));

    draw_title_bar(
        buf,
        area,
        theme,
        model,
        &grid,
        book.sheet_dirty(book.active),
        area.y,
    );
    let (tabs, tab_y) = if chrome.show_tabs {
        (draw_tab_strip(buf, area, theme, book, area.y + 1), Some(area.y + 1))
    } else {
        (Vec::new(), None)
    };
    let sheet = Sheet { theme, grid: &grid, state, window, chrome };
    draw_label_row(buf, area, &sheet, area.y + chrome.first_data_y - 1);

    let rows = grid.row_count();
    let mut hits = HitMap {
        columns: Vec::new(),
        tabs,
        tab_y,
        gutter_width: chrome.gutter_width,
        first_data_y: chrome.first_data_y,
        data_rows: chrome.data_rows,
        first_row: state.selection.row_scroll,
        row_count: rows,
    };
    let mut x = chrome.gutter_width;
    for col in window.first..=window.last {
        if col >= grid.column_count() {
            break;
        }
        let width = u16::try_from(grid.column_width(col)).unwrap_or(0);
        hits.columns.push(ColumnHit { x, width, col });
        // The trailing rule.
        x = x.saturating_add(width).saturating_add(1);
    }

    if rows == 0 {
        let notice = "this file has no rows";
        let y = area.y + chrome.first_data_y + chrome.data_rows / 2;
        let centre = area.x
            + (area.width.saturating_sub(u16::try_from(notice.len()).unwrap_or(0))) / 2;
        let _ = put(buf, area, centre, y, notice, paint(theme, theme.text_dim, theme.background));
    } else {
        let last = rows.min(state.selection.row_scroll + usize::from(chrome.data_rows));
        for (offset, row) in (state.selection.row_scroll..last).enumerate() {
            let y = area.y + chrome.first_data_y + u16::try_from(offset).unwrap_or(0);
            draw_grid_row(buf, area, &sheet, row, y);
        }
        draw_scrollbar(buf, area, theme, chrome, rows, state.selection.row_scroll);
    }

    let bottom = area.y + area.height.saturating_sub(1);
    if chrome.show_prompt {
        draw_prompt_line(buf, area, theme, state, bottom.saturating_sub(1));
    }
    draw_status_bar(buf, area, theme, state, &grid, totals, bottom);

    if state.toggles.help {
        draw_help(buf, area, theme);
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use cells_core::edit::CellEdit;
    use cells_core::model::model_from_bytes;
    use cells_core::theme::default_theme;
    use cells_core::workbook::make_workbook;

    fn loaded_book(files: &[(&str, &str)]) -> Workbook {
        let paths: Vec<String> = files.iter().map(|&(path, _)| path.to_owned()).collect();
        let mut book = make_workbook(paths);
        for (index, &(path, csv)) in files.iter().enumerate() {
            let model = model_from_bytes(csv.as_bytes().to_vec(), b',', path.to_owned());
            book = book.put_sheet_model(index, model, None);
        }
        book
    }

    fn row_text(buf: &Buffer, area: Rect, y: u16) -> String {
        (area.left()..area.right())
            .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
            .collect()
    }

    #[test]
    fn compute_viewport_accounts_for_tabs_prompt_and_tiny_terminals() {
        let single = loaded_book(&[("a.csv", "a,b\n1,2\n")]);
        let view = single.active_view();
        let vp_single = compute_viewport(&single, &view, 80, 20);
        // 3 reserved rows: title, column labels, status.
        assert_eq!(vp_single.data_rows, 17);

        let multi = loaded_book(&[("a.csv", "a,b\n1,2\n"), ("b.csv", "x,y\n3,4\n")]);
        let vp_multi = compute_viewport(&multi, &multi.active_view(), 80, 20);
        // Tab strip costs 1 additional row.
        assert_eq!(vp_multi.data_rows, 16);

        let mut with_prompt = single.active_view();
        with_prompt.prompt.kind = PromptKind::Search;
        let vp_prompt = compute_viewport(&single, &with_prompt, 80, 20);
        assert_eq!(vp_prompt.data_rows, 16);

        // Clamps safely on tiny dimensions without underflow.
        let tiny = compute_viewport(&single, &view, 4, 2);
        assert_eq!(tiny.data_rows, 1);
        assert_eq!(tiny.grid_width, 8);
    }

    #[test]
    fn render_frame_empty_document_shows_notice() {
        let book = loaded_book(&[("empty.csv", "")]);
        let view = book.active_view();
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 80, height: 12 };
        let mut buf = Buffer::empty(area);

        let hits = render_frame(&mut buf, area, &book, &view, &theme, None);
        assert_eq!(hits.first_data_y, 2);
        assert_eq!(hits.columns, []);

        let screen: String = (0..area.height).map(|y| row_text(&buf, area, y)).collect();
        assert!(screen.contains("this file has no rows"));
    }

    #[test]
    fn render_frame_draws_grid_dirty_marker_hitmap_and_tabs() {
        let book = loaded_book(&[
            ("dir/first.csv", "name,val\nalice,10\nbob,20\n"),
            ("dir/second.csv", "k,v\nx,1\n"),
        ]);
        let book = book.commit_edits(vec![CellEdit {
            row: 1,
            col: 1,
            text: "99".to_owned(),
        }]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 100, 15);
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 100, height: 15 };
        let mut buf = Buffer::empty(area);

        let hits = render_frame(&mut buf, area, &book, &view, &theme, None);
        assert_eq!(hits.first_data_y, 3);
        assert_eq!(hits.columns.len(), 2);
        assert_eq!(hits.columns[0].col, 0);
        assert_eq!(hits.columns[1].col, 1);
        assert_eq!(hits.columns[0].x, hits.gutter_width);

        let title = row_text(&buf, area, 0);
        assert!(title.contains("cells"));
        assert!(title.contains("first.csv"));
        assert!(title.contains("+ "));

        let tabs = row_text(&buf, area, 1);
        assert!(tabs.contains("1 "));
        assert!(tabs.contains("2 "));

        let data_row_1 = row_text(&buf, area, 4);
        assert!(data_row_1.contains("alice"));
        assert!(data_row_1.contains("99"));
    }

    #[test]
    fn render_frame_draws_help_prompt_insert_and_range_totals() {
        let book = loaded_book(&[("nums.csv", "a,b\n10,20\n30,40\n")]);
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 100, height: 42 };

        // Help overlay
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, area.width, area.height);
        view.toggles.help = true;
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let screen: String = (0..area.height).map(|y| row_text(&buf, area, y)).collect();
        assert!(screen.contains("Keys"));
        assert!(screen.contains("quit"));
        assert!(screen.contains("Tab"));

        // Prompt line
        view.toggles.help = false;
        view.prompt.kind = PromptKind::Goto;
        view.prompt.input = CellInput::from_text("B2".to_owned());
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let prompt_line = row_text(&buf, area, area.height - 2);
        assert!(prompt_line.contains("goto"));
        assert!(prompt_line.contains("B2"));

        // Insert mode badge and block caret
        view.prompt.kind = PromptKind::None;
        view.input = Some(CellInput { text: "hello".to_owned(), caret: 2 });
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains("-- INSERT --"));
        assert!(status.contains("he\u{2588}llo"));

        // Range totals in status bar
        view.input = None;
        view.selection.anchor = Some(CellAddress { col: 0, row: 1 });
        view.selection.row = 2;
        view.selection.col = 1;
        let totals = Totals { count: 4, sum: 100.0, min: 10.0, max: 40.0, decimals: 0 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, Some(&totals));
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains("A2:B3"));
        assert!(status.contains("2\u{d7}2"));
        assert!(status.contains("count 4"));
        assert!(status.contains("sum 100"));
        assert!(status.contains("min 10"));
        assert!(status.contains("max 40"));
    }

    #[test]
    fn render_frame_monochrome_uses_default_style() {
        let book = loaded_book(&[("mono.csv", "a,b\n1,2\n")]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 60, 10);
        let theme = default_theme(ColorSupport::None);
        let area = Rect { x: 0, y: 0, width: 60, height: 10 };
        let mut buf = Buffer::empty(area);

        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        for y in 0..area.height {
            for x in 0..area.width {
                let cell = buf.cell((x, y)).expect("cell in bounds");
                assert_eq!(cell.fg, Color::Reset);
                assert_eq!(cell.bg, Color::Reset);
            }
        }
    }

    #[test]
    fn typed_body_scrolls_long_text_under_caret() {
        let input = CellInput { text: "abcdefghij".to_owned(), caret: 10 };
        assert_eq!(typed_body(&input, 5), "fghij");

        let early = CellInput { text: "abcdefghij".to_owned(), caret: 2 };
        assert_eq!(typed_body(&early, 5), "abcd\u{2026}");
    }

    #[test]
    fn fit_tabs_falls_back_to_basenames_and_ellipsized_window() {
        let mut book = loaded_book(&[
            ("/very/long/path/one.csv", "a\n1\n"),
            ("/very/long/path/two.csv", "a\n2\n"),
            ("/very/long/path/three.csv", "a\n3\n"),
            ("/very/long/path/four.csv", "a\n4\n"),
        ]);
        book = book.select_file(2);

        let wide = fit_tabs(&book, 200);
        assert_eq!((wide.first, wide.last), (0, 3));
        assert!(wide.labels[0].contains("/very/long/path/one.csv"));

        let medium = fit_tabs(&book, 60);
        assert_eq!((medium.first, medium.last), (0, 3));
        assert!(!medium.labels[0].contains("/very/long/path/"));

        let narrow = fit_tabs(&book, 20);
        assert!(narrow.first <= 2 && narrow.last >= 2);
        assert!(narrow.first > 0 || narrow.last < 3);
    }

    #[test]
    fn measure_spill_spills_text_but_not_numbers_and_stops_at_cursor() {
        let long_banner = "A".repeat(45);
        let long_number = "9".repeat(45);
        let csv = format!("{long_banner},,,\n{long_number},,,\naaaa,bbbb,cccc,dddd\n");
        let book = loaded_book(&[("spill.csv", &csv)]);
        let model = book.active_model().expect("model loaded");
        let edits = book.active_edits();
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 40, 20);
        let grid = Grid::new(model, &edits, &view);
        let window = ColumnWindow { first: 0, last: 3 };

        // Text wider than its column spills across empty cells to the right.
        let text_spill = measure_spill(&grid, &view, window, 0, 0, grid.cell(0, 0));
        assert!(text_spill.columns > 0);

        // Numbers never spill.
        let num_spill = measure_spill(&grid, &view, window, 1, 0, grid.cell(1, 0));
        assert_eq!(num_spill.columns, 0);

        // Cursor on column 1 stops column 0 from spilling onto it.
        view.selection.row = 0;
        view.selection.col = 1;
        let blocked = measure_spill(&grid, &view, window, 0, 0, grid.cell(0, 0));
        assert_eq!(blocked.columns, 0);
    }

    #[test]
    fn wide_unicode_keeps_vertical_rules_aligned() {
        let csv = "Name,Notes,Val\nAlvarez,plain,1\nTanaka \u{5065}\u{592a},Tokyo/\u{6771}\u{4eac},2\n";
        let book = loaded_book(&[("unicode.csv", csv)]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 80, 12);
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 80, height: 12 };
        let mut buf = Buffer::empty(area);

        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let rule_positions = |y: u16| -> Vec<u16> {
            (0..area.width)
                .filter(|&x| buf.cell((x, y)).is_some_and(|cell| cell.symbol() == RULE))
                .collect()
        };
        let header_rules = rule_positions(1);
        // Gutter separator plus the 3 column rules.
        assert_eq!(header_rules.len(), 4);
        assert_eq!(rule_positions(2), header_rules);
        assert_eq!(rule_positions(3), header_rules);
        assert_eq!(rule_positions(4), header_rules);
    }

    #[test]
    fn embedded_newlines_and_tabs_render_visibly() {
        assert_eq!(display_text("plain"), "plain");
        assert_eq!(display_text("line one\nline two"), "line one\u{21b5}line two");
        assert_eq!(display_text("line one\r\nline two"), "line one\u{21b5}line two");
        assert_eq!(display_text("a\tb"), "a b");

        let book = loaded_book(&[("nl.csv", "a,b\n\"one\ntwo\",ok\n")]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 60, 10);
        view.selection.row = 1;
        view.selection.col = 0;
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 60, height: 10 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);

        let row_line = row_text(&buf, area, 3);
        assert!(row_line.contains("one\u{21b5}two"));
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains("one\u{21b5}two"));
    }

    #[test]
    fn help_overlay_fits_in_80x24_without_clipping_bottom_border() {
        let book = loaded_book(&[("h.csv", "a,b\n1,2\n")]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 80, 24);
        view.toggles.help = true;
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 80, height: 24 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);

        let screen: String = (0..area.height).map(|y| row_text(&buf, area, y)).collect();
        assert!(screen.contains("\u{256d}"));
        assert!(screen.contains("\u{2570}"));
        assert!(screen.contains("\u{256f}"));
        assert!(screen.contains("quit"));
        assert!(screen.contains("Esc or ? to close"));
    }

    #[test]
    fn header_and_banner_rows_use_header_palette() {
        let csv = "TITLE\n\ncol_a,col_b\n1,2\n";
        let book = loaded_book(&[("hdr.csv", csv)]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 60, 12);
        // Move cursor off rows 0 and 2 so we inspect their own styling.
        view.selection.row = 3;
        view.selection.col = 0;
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 60, height: 12 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);

        let banner_cell = buf.cell((4, 2)).expect("banner cell");
        assert_eq!(banner_cell.fg, to_color(theme.header_fg, theme.support));
        assert!(banner_cell.modifier.contains(Modifier::BOLD));

        let header_cell = buf.cell((4, 4)).expect("header cell");
        assert_eq!(header_cell.fg, to_color(theme.header_fg, theme.support));
        assert_eq!(header_cell.bg, to_color(theme.header_bg, theme.support));
        assert!(header_cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn scroll_indicators_and_gutter_rule_render_when_clipped() {
        let csv = "a,b,c,d,e\n1,2,3,4,5\n6,7,8,9,10\n11,12,13,14,15\n16,17,18,19,20\n21,22,23,24,25\n";
        let book = loaded_book(&[("scroll.csv", csv)]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 20, 6);
        view.selection.col_scroll = 1;
        view.selection.row_scroll = 2;
        view.selection.row = 2;
        view.selection.col = 1;
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 20, height: 6 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);

        let labels = row_text(&buf, area, 1);
        assert!(labels.contains('\u{25c0}'), "left indicator missing: {labels:?}");
        assert!(labels.contains('\u{25b6}'), "right indicator missing: {labels:?}");
        assert_eq!(buf.cell((3, 1)).map(ratatui::buffer::Cell::symbol), Some(RULE));
        let thumb_count = (2..5u16)
            .filter(|&y| buf.cell((19, y)).is_some_and(|cell| cell.symbol() == "\u{2503}"))
            .count();
        assert!(thumb_count >= 1);
    }

    #[test]
    fn status_bar_shows_visual_badge_truncates_middle_and_scrolls_caret() {
        let long = "x".repeat(120);
        let csv = format!("a,b\n{long},2\n");
        let book = loaded_book(&[("s.csv", &csv)]);
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 60, 10);
        view.selection.row = 1;
        view.selection.col = 0;
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 60, height: 10 };

        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains('\u{2026}'), "long cell should ellipsize: {status:?}");
        assert!(status.contains("? help"));

        view.selection.sticky = true;
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains("-- VISUAL --"), "missing visual badge: {status:?}");

        view.selection.sticky = false;
        view.input = Some(CellInput { text: long.clone(), caret: long.len() });
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);
        let status = row_text(&buf, area, area.height - 1);
        assert!(status.contains('\u{2588}'), "caret should stay visible: {status:?}");
    }

    #[test]
    fn title_bar_tags_non_comma_delimiter_and_tabs_separate_entries() {
        let mut book = loaded_book(&[("a.tsv", "x\ty\n1\t2\n"), ("b.tsv", "p\tq\n3\t4\n")]);
        if let Some(sheet) = book.sheets.get_mut(0)
            && let Some(model) = sheet.model.as_mut()
        {
            model.doc.delimiter = b'\t';
        }
        let mut view = book.active_view();
        view.viewport = compute_viewport(&book, &view, 80, 12);
        let theme = default_theme(ColorSupport::TrueColor);
        let area = Rect { x: 0, y: 0, width: 80, height: 12 };
        let mut buf = Buffer::empty(area);
        let _ = render_frame(&mut buf, area, &book, &view, &theme, None);

        assert!(row_text(&buf, area, 0).contains("TSV"));
        assert!(row_text(&buf, area, 1).contains(RULE));
    }
}
