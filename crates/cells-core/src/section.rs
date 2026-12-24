//! Finding the blocks a reader sees, using structure alone.
//!
//! None of this moves a cell. It decides how the heatmap is scaled and where
//! `[` and `]` land.

use crate::document::Document;
use crate::types::{CellType, column_label, display_width, looks_like_path, parse_number, trim_ascii};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SectionKind {
    /// Header row plus data rows, or bare data with synthetic labels.
    #[default]
    Table,
    /// Metadata pairs such as `Profile Duration:,"26.657 seconds"`.
    KeyValue,
    /// Banner text with no tabular payload.
    TitleOnly,
}

impl SectionKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::KeyValue => "key-value",
            Self::TitleOnly => "title",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    pub kind: CellType,
    /// Widest cell including the header, uncapped.
    pub content_width: usize,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
}

impl Default for ColumnInfo {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: CellType::Empty,
            content_width: 1,
            min_value: None,
            max_value: None,
        }
    }
}

/// The document rows a section's payload covers.
///
/// Listed for a text file, where what survives the blank lines, banners and
/// repeated headers between blocks is an arbitrary set of rows. A Parquet sheet
/// is one table whose payload is every row under the header, and listing twelve
/// million of them would spend a hundred megabytes saying `1, 2, 3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionRows {
    Listed(Vec<usize>),
    /// Every row in `start..end`.
    Run { start: usize, end: usize },
}

impl Default for SectionRows {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

impl SectionRows {
    pub const fn len(&self) -> usize {
        match self {
            Self::Listed(rows) => rows.len(),
            Self::Run { start, end } => end.saturating_sub(*start),
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn first(&self) -> Option<usize> {
        self.get(0)
    }

    pub fn last(&self) -> Option<usize> {
        self.len().checked_sub(1).and_then(|index| self.get(index))
    }

    pub fn get(&self, index: usize) -> Option<usize> {
        match self {
            Self::Listed(rows) => rows.get(index).copied(),
            Self::Run { start, end } => {
                start.checked_add(index).filter(|row| row < end)
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        let (listed, run) = match self {
            Self::Listed(rows) => (Some(rows.iter().copied()), None),
            Self::Run { start, end } => (None, Some(*start..*end)),
        };
        listed.into_iter().flatten().chain(run.into_iter().flatten())
    }

    /// These rows and then those, which is what merging two blocks comes to.
    pub fn followed_by(self, next: &Self) -> Self {
        let mut rows: Vec<usize> = self.iter().collect();
        rows.extend(next.iter());
        Self::Listed(rows)
    }
}

/// A run of document rows that share one column layout.
///
/// The grid draws the whole document rather than a section at a time, so a
/// section is no longer a layout unit: it scopes the numeric range a heatmap
/// tint is measured against, and it gives `[` and `]` somewhere to jump to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    pub title: String,
    pub kind: SectionKind,
    pub header_row: Option<usize>,
    /// Document row indices, in file order.
    pub rows: SectionRows,
    pub columns: Vec<ColumnInfo>,
    /// Document rows the section covers end to end, banner and header rows
    /// included, and across the blank rows that separated any blocks merged
    /// into it. `rows` holds only the payload, so this is the wider of the two.
    pub first_row: usize,
    pub last_row: usize,
}

impl Section {
    pub const fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub const fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Fills in column names, types, widths and numeric ranges.
    ///
    /// Reads every cell of the section, so it is only ever run over a text
    /// document. A Parquet sheet's answers come from its schema and its footer,
    /// which know them without looking.
    pub fn analyzed(self, doc: &Document) -> Self {
        let header_width = self.header_row.map_or(0, |row| doc.field_count(row));
        let width = header_width.max(widest_row(doc, &self.rows)).max(1);
        let columns = (0..width).map(|col| measure_column(doc, &self, col)).collect();
        Self { columns, ..self }
    }

    /// Name used by `--dump`.
    ///
    /// Falls back to the header or first key when the section carries no title
    /// of its own.
    pub fn label(&self, doc: &Document) -> String {
        if !self.title.is_empty() {
            return self.title.clone();
        }

        // No banner and no header: the first cell that carries text is the best
        // name available, which is how `Hypervisor Info:` and similar blocks
        // get labelled.
        if self.header_row.is_none()
            && let Some(first) = self.rows.first()
            && let Some(text) = (0..self.column_count())
                .map(|col| trim_ascii(doc.cell(first, col)))
                .find(|text| !text.is_empty())
        {
            return text.to_owned();
        }

        if let Some(header) = self.header_row {
            let label = (0..doc.field_count(header).min(3))
                .map(|col| trim_ascii(doc.cell(header, col)))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" / ");
            if !label.is_empty() {
                return label;
            }
        }

        format!("Line {}", doc.line(self.first_row))
    }
}

/// A row carrying a single non-empty cell in the first column.
///
/// A trailing colon is ambiguous: `Command Line Arguments:` is a key whose
/// value is absent, while `EVENT DEFINITION (INI) FILES USED:` heads the lines
/// beneath it. What separates them is what follows. A key sits among other
/// keys, so the next row also starts with text; a heading is followed by rows
/// indented into the second column.
fn is_title_row(doc: &Document, row: usize, next: Option<usize>) -> bool {
    if doc.non_empty_count(row) != 1 {
        return false;
    }
    let text = trim_ascii(doc.cell(row, 0));
    if text.is_empty() {
        return false;
    }
    if !text.ends_with(':') {
        return true;
    }
    next.is_some_and(|following| doc.cell(following, 0).is_empty())
}

fn is_key_value_row(doc: &Document, row: usize) -> bool {
    if doc.field_count(row) > 2 {
        return false;
    }
    let key = trim_ascii(doc.cell(row, 0));
    !key.is_empty() && key.ends_with(':')
}

fn row_has_numeric(doc: &Document, row: usize) -> bool {
    (0..doc.field_count(row)).any(|col| parse_number(doc.cell(row, col)).is_some())
}

/// A header labels the row below it.
///
/// Same width, no numbers of its own, and either the row below carries numbers
/// or the block is wide enough that a text-only table is the only sensible
/// reading.
fn is_header_row(doc: &Document, row: usize, next: Option<usize>) -> bool {
    let width = doc.field_count(row);
    let Some(following) = next else { return false };
    if width < 2 || doc.field_count(following) != width || row_has_numeric(doc, row) {
        return false;
    }
    row_has_numeric(doc, following) || width >= 3
}

fn widest_row(doc: &Document, rows: &SectionRows) -> usize {
    rows.iter().map(|row| doc.field_count(row)).max().unwrap_or(0)
}

fn section_from_block(doc: &Document, block: &[usize]) -> Section {
    let first_row = block.first().copied().unwrap_or(0);
    let last_row = block.last().copied().unwrap_or(0);

    let banner_rows = block
        .iter()
        .enumerate()
        .take_while(|&(index, &row)| is_title_row(doc, row, block.get(index + 1).copied()))
        .count();
    let title = block
        .iter()
        .take(banner_rows)
        .map(|&row| trim_ascii(doc.cell(row, 0)))
        .collect::<Vec<_>>()
        .join(" \u{b7} ");

    let Some(body) = block.get(banner_rows..).filter(|body| !body.is_empty()) else {
        // A pure banner. The title rows stay as the payload so the section still
        // covers the rows it named.
        return Section {
            title,
            kind: SectionKind::TitleOnly,
            header_row: None,
            rows: SectionRows::Listed(block.to_vec()),
            columns: Vec::new(),
            first_row,
            last_row,
        };
    };

    let head = body.first().copied().unwrap_or(0);
    if is_header_row(doc, head, body.get(1).copied()) {
        return Section {
            title,
            kind: SectionKind::Table,
            header_row: Some(head),
            rows: SectionRows::Listed(body.get(1..).unwrap_or_default().to_vec()),
            columns: Vec::new(),
            first_row,
            last_row,
        };
    }

    let pairs = body.iter().filter(|&&row| is_key_value_row(doc, row)).count();
    let narrow = body.iter().map(|&row| doc.field_count(row)).max().unwrap_or(0) <= 2;
    // Else bare data, which gets synthetic labels.
    let kind = if narrow && (pairs * 2 >= body.len() || body.len() == 1) {
        SectionKind::KeyValue
    } else {
        SectionKind::Table
    };

    Section {
        title,
        kind,
        header_row: None,
        rows: SectionRows::Listed(body.to_vec()),
        columns: Vec::new(),
        first_row,
        last_row,
    }
}

fn same_header_cells(doc: &Document, a: Option<usize>, b: Option<usize>) -> bool {
    let (Some(left), Some(right)) = (a, b) else { return false };
    let width = doc.field_count(left);
    width == doc.field_count(right)
        && (0..width).all(|col| doc.cell(left, col) == doc.cell(right, col))
}

/// Folds runs of blocks that repeat the same header into one section.
///
/// A uProf hotspot report prints `Function,File,Line,SourceCode,"CPU_TIME"`
/// once per hot function; merging them means the heatmap scales those 60 rows
/// against one range, so the hot function is the one that glows.
fn merge_repeated_headers(doc: &Document, sections: Vec<Section>) -> Vec<Section> {
    let mut merged: Vec<Section> = Vec::with_capacity(sections.len());
    for section in sections {
        let mergeable = merged.last().is_some_and(|current| {
            current.kind == SectionKind::Table
                && section.kind == SectionKind::Table
                && same_header_cells(doc, current.header_row, section.header_row)
                && (section.title.is_empty() || section.title == current.title)
        });
        match mergeable.then(|| merged.pop()).flatten() {
            Some(mut current) => {
                let rows = std::mem::take(&mut current.rows).followed_by(&section.rows);
                merged.push(Section { rows, last_row: section.last_row, ..current });
            }
            None => merged.push(section),
        }
    }
    merged
}

/// True when a section is nothing but one wide all-text row.
///
/// That is the shape of a header separated from its data by blank lines.
fn is_loose_header(doc: &Document, section: &Section) -> bool {
    section.kind == SectionKind::Table
        && section.header_row.is_none()
        && section.rows.len() == 1
        && section.rows.first().is_some_and(|row| {
            doc.field_count(row) >= 3 && !row_has_numeric(doc, row)
        })
}

fn rows_all_have_width(doc: &Document, section: &Section, width: usize) -> bool {
    !section.rows.is_empty()
        && section.rows.iter().all(|row| doc.field_count(row) == width)
}

/// Lets a later block adopt a header printed once, far above it.
///
/// Some reports print the column names once and then emit block after block of
/// rows beneath them, separated by blank lines and sub-headings. uProf's PCM
/// output does exactly that with `#core,cpu:0,cpu:1,...`. Any later block of
/// the same width and without a header of its own adopts the loose one, which
/// is the difference between 513 columns named `cpu:0..cpu:511` and 513 named
/// `A..SW`.
fn apply_loose_headers(doc: &Document, mut sections: Vec<Section>) -> Vec<Section> {
    let mut pending: Option<usize> = None;
    let mut pending_width = 0usize;
    let mut donors: Vec<usize> = Vec::new();

    for index in 0..sections.len() {
        let (loose_row, adopts) = match sections.get(index) {
            Some(section) if is_loose_header(doc, section) => (section.rows.first(), false),
            Some(section) => (
                None,
                pending.is_some()
                    && section.kind == SectionKind::Table
                    && section.header_row.is_none()
                    && rows_all_have_width(doc, section, pending_width),
            ),
            None => (None, false),
        };

        if let Some(row) = loose_row {
            pending = Some(row);
            pending_width = doc.field_count(row);
            donors.push(index);
            continue;
        }
        if !adopts {
            continue;
        }
        if let Some(target) = sections.get_mut(index) {
            target.header_row = pending;
        }
        // The donor still holds that row as its only payload. Recast it as a
        // banner so the row stays reachable without pretending to be a one-row
        // table.
        for &donor in &donors {
            if let Some(section) = sections.get_mut(donor) {
                section.kind = SectionKind::TitleOnly;
            }
        }
        donors.clear();
    }
    sections
}

/// A banner alone in its block belongs to the table that follows it.
///
/// Transferring the title costs nothing on screen, since the banner row is
/// still drawn where it was written, and it is the difference between `--dump`
/// listing distinct names and listing the same column list over and over.
fn donate_titles(sections: Vec<Section>) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::with_capacity(sections.len());
    let mut held: Option<Section> = None;

    for mut section in sections {
        if let Some(candidate) = held.take() {
            if section.kind == SectionKind::TitleOnly || !section.title.is_empty() {
                out.push(candidate);
            } else {
                section.title = candidate.title;
                section.first_row = candidate.first_row;
            }
        }
        if section.kind == SectionKind::TitleOnly && !section.title.is_empty() {
            held = Some(section);
        } else {
            out.push(section);
        }
    }
    out.extend(held);
    out
}

/// Splits the document into sections using structural heuristics only.
///
/// No knowledge of any particular report format.
pub fn detect_sections(doc: &Document) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut block: Vec<usize> = Vec::new();

    for row in 0..=doc.row_count() {
        if row == doc.row_count() || doc.row_blank(row) {
            if !block.is_empty() {
                sections.push(section_from_block(doc, &block));
                block.clear();
            }
        } else {
            block.push(row);
        }
    }

    let merged = merge_repeated_headers(doc, sections);
    donate_titles(apply_loose_headers(doc, merged))
}

fn column_name(doc: &Document, section: &Section, col: usize) -> String {
    if let Some(header) = section.header_row {
        let text = trim_ascii(doc.cell(header, col));
        return if text.is_empty() { column_label(col) } else { text.to_owned() };
    }
    match (section.kind, col) {
        (SectionKind::KeyValue, 0) => "Key".to_owned(),
        (SectionKind::KeyValue, 1) => "Value".to_owned(),
        _ => column_label(col),
    }
}

fn measure_column(doc: &Document, section: &Section, col: usize) -> ColumnInfo {
    let name = column_name(doc, section, col);
    let mut content_width = display_width(&name).max(1);
    let mut all_numbers = true;
    let mut all_paths = true;
    let mut any_value = false;
    let mut min_value: Option<f64> = None;
    let mut max_value: Option<f64> = None;

    for row in section.rows.iter() {
        let value = doc.cell(row, col);
        content_width = content_width.max(display_width(value));
        if value.is_empty() {
            continue;
        }
        any_value = true;
        if let Some(number) = parse_number(value) {
            all_paths = false;
            min_value = Some(min_value.map_or(number, |seen: f64| seen.min(number)));
            max_value = Some(max_value.map_or(number, |seen: f64| seen.max(number)));
        } else {
            all_numbers = false;
            all_paths = all_paths && looks_like_path(value);
        }
    }

    let kind = if !any_value {
        CellType::Empty
    } else if all_numbers {
        CellType::Number
    } else if all_paths {
        CellType::Path
    } else {
        CellType::Text
    };

    ColumnInfo { name, kind, content_width, min_value, max_value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{cell_text, load_fixture, parse_csv, section_named};

    #[test]
    fn report_csv_splits_into_the_blocks_a_reader_sees() {
        let model = load_fixture("report.csv");
        assert_eq!(model.sections.len(), 16);
        assert_eq!(
            model.sections[0].label(&model.doc),
            "AMD uProf (Version:6.1.0.0) \u{b7} PERFORMANCE ANALYSIS REPORT"
        );

        let hottest =
            section_named(&model, "10 HOTTEST FUNCTIONS (Sort Event - CPU_TIME)");
        assert_eq!(hottest.kind, SectionKind::Table);
        assert!(hottest.header_row.is_some());
        assert_eq!(hottest.row_count(), 10);
        assert_eq!(hottest.column_count(), 3);
        assert_eq!(hottest.columns[0].name, "FUNCTION");
        assert_eq!(hottest.columns[1].name, "CPU_TIME (seconds)");
        assert_eq!(hottest.columns[2].name, "Module");
    }

    #[test]
    fn metadata_blocks_are_recognised_as_key_value_pairs() {
        let model = load_fixture("report.csv");
        let execution = section_named(&model, "EXECUTION");
        assert_eq!(execution.kind, SectionKind::KeyValue);
        assert_eq!(execution.header_row, None);
        assert_eq!(execution.columns[0].name, "Key");
        assert_eq!(execution.columns[1].name, "Value");
        assert_eq!(cell_text(&model, execution, 0, 0), "Target Path:");
        // A key with no value keeps its row rather than being mistaken for a
        // banner.
        assert_eq!(cell_text(&model, execution, 1, 0), "Command Line Arguments:");
        assert!(cell_text(&model, execution, 1, 1).is_empty());
    }

    #[test]
    fn columns_take_their_type_from_every_value_in_them() {
        let model = load_fixture("report.csv");
        let summary = section_named(&model, "FUNCTION SUMMARY");
        assert_eq!(summary.columns[0].kind, CellType::Text);
        assert_eq!(summary.columns[1].kind, CellType::Number);
        assert_eq!(summary.columns[2].kind, CellType::Path);
        assert_eq!(summary.columns[1].min_value, Some(0.02));
        assert_eq!(summary.columns[1].max_value, Some(10.82));
    }

    #[test]
    fn blocks_repeating_one_header_become_a_single_section() {
        let model = load_fixture("report.csv");
        let detail = section_named(&model, "Function Detail Data");
        assert_eq!(detail.kind, SectionKind::Table);
        assert_eq!(detail.column_count(), 5);
        assert_eq!(detail.row_count(), 60);
        // The merged span runs from the banner on line 95 to the last detail
        // row on line 172, blank separators and repeated headers included.
        assert_eq!(model.doc.line(detail.first_row), 95);
        assert_eq!(model.doc.line(detail.last_row), 172);

        // The trailing `__sin_fma` block has a narrower header, so it stays
        // separate.
        let orphan = section_named(&model, "Function / CPU_TIME (seconds)");
        assert_eq!(orphan.column_count(), 2);
        assert_eq!(orphan.row_count(), 1);
    }

    #[test]
    fn empty_cells_are_left_empty() {
        // The file abbreviates: `LU_factor` is named once and the source rows
        // beneath it leave the cell blank. They are drawn where they were
        // written, so nothing is filled in on their behalf.
        let model = load_fixture("report.csv");
        let detail = section_named(&model, "Function Detail Data");
        assert_eq!(cell_text(&model, detail, 0, 0), "LU_factor");
        assert!(cell_text(&model, detail, 3, 0).is_empty());
        assert!(cell_text(&model, detail, 3, 1).is_empty());
    }

    #[test]
    fn every_row_belongs_to_the_section_that_covers_it() {
        let model = load_fixture("report.csv");
        // Line 82 is the FUNCTION SUMMARY banner, 83 its header, 84 its first
        // row. All three answer with the same section even though only the last
        // is payload.
        let banner = model.section_index_for_row(81);
        assert!(banner.is_some());
        assert_eq!(model.section_index_for_row(82), banner);
        assert_eq!(model.section_index_for_row(83), banner);
        assert_eq!(
            model.sections[banner.unwrap()].label(&model.doc),
            "FUNCTION SUMMARY"
        );

        // The blank line between two blocks belongs to neither.
        assert_eq!(model.section_index_for_row(80), None);
        assert!(model.section_for_row(80).is_none());
    }

    #[test]
    fn rows_indented_under_a_colon_make_it_a_heading() {
        let model = parse_csv("FILES USED:\n,first.ini\n,second.ini\n");
        assert_eq!(model.sections.len(), 1);
        assert_eq!(model.sections[0].title, "FILES USED:");
        assert_eq!(model.sections[0].row_count(), 2);
    }

    #[test]
    fn a_neighbouring_key_makes_a_colon_a_key() {
        let model = parse_csv("Arguments:\nDirectory:,/tmp\n");
        assert_eq!(model.sections.len(), 1);
        assert!(model.sections[0].title.is_empty());
        assert_eq!(model.sections[0].kind, SectionKind::KeyValue);
        assert_eq!(model.sections[0].row_count(), 2);
    }

    #[test]
    fn pcm_core_csv_adopts_the_header_printed_once_above_its_data() {
        let model = load_fixture("pcm_core.csv");
        assert_eq!(model.doc.max_field_count, 513);

        let utilization = section_named(&model, "Pipeline Utilization Analysis");
        assert_eq!(utilization.column_count(), 513);
        assert_eq!(utilization.row_count(), 7);
        assert!(utilization.header_row.is_some());
        assert_eq!(utilization.columns[0].name, "#core");
        assert_eq!(utilization.columns[1].name, "cpu:0");
        assert_eq!(utilization.columns[512].name, "cpu:511");
        assert_eq!(utilization.columns[1].kind, CellType::Number);

        // A second block further down shares the same detached header.
        let indicators = section_named(&model, "C1. GENOA MULTEVENT CORE INDICATORS");
        assert_eq!(indicators.header_row, utilization.header_row);
        assert_eq!(indicators.column_count(), 513);
    }

    #[test]
    fn a_banner_alone_in_its_block_names_the_table_below_it() {
        let model = parse_csv("SUMMARY\n\nname,value\nalpha,1\nbeta,2\n");
        assert_eq!(model.sections.len(), 1);
        assert_eq!(model.sections[0].title, "SUMMARY");
        assert_eq!(model.sections[0].columns[0].name, "name");
        assert_eq!(model.sections[0].row_count(), 2);
    }

    #[test]
    fn column_widths_are_measured_across_the_whole_file() {
        let model = load_fixture("report.csv");
        assert_eq!(model.column_width.len(), 5);

        // A column letter spans every block now, so its width has to cover the
        // widest cell any of them puts there.
        for section in &model.sections {
            for (col, info) in section.columns.iter().enumerate() {
                assert!(model.column_width[col] >= info.content_width);
            }
        }

        // Column B is the metadata value column, the CPU_TIME column and the
        // File column all at once. The metadata is what sets its width, and the
        // hotspot table on its own would have asked for far less.
        let execution = section_named(&model, "EXECUTION");
        let summary = section_named(&model, "FUNCTION SUMMARY");
        assert_eq!(model.column_width[1], execution.columns[1].content_width);
        assert!(model.column_width[1] > summary.columns[1].content_width);
    }
}
