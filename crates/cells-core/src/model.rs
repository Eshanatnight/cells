//! A parsed file: the document, its sections, and the two tables the grid reads.

use crate::document::{Document, parse_document, read_file_bytes};
use crate::section::{Section, detect_sections};
use crate::types::display_width;

/// Which section covers each document row.
///
/// Measured row by row for a text file, which is a stack of unrelated blocks
/// with gaps between them, and the lookup is one indexed read. A Parquet sheet
/// is a single table with no gaps and no banners, so the answer is the same for
/// every row and a vector of twelve million of them would be two hundred
/// megabytes spelling `Some(0)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowSections {
    Measured(Vec<Option<usize>>),
    OneTable,
}

impl Default for RowSections {
    fn default() -> Self {
        Self::Measured(Vec::new())
    }
}

/// A parsed file.
///
/// Both derived tables are computed once at load, because nothing about them
/// depends on the view. Neither is ever patched to agree with the document: for
/// a text file an edit is read through an overlay and the file itself never
/// moves, and for a Parquet sheet both come from the schema and the footer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Model {
    pub doc: Document,
    pub sections: Vec<Section>,
    /// Widest cell in each column across the whole file. The grid spans the
    /// whole document, so a column letter is global and its width has to be too.
    pub column_width: Vec<usize>,
    pub row_section: RowSections,
}

fn measure_column_widths(doc: &Document) -> Vec<usize> {
    let mut widths = vec![1usize; doc.max_field_count];
    for row in 0..doc.row_count() {
        for col in 0..doc.field_count(row) {
            if let Some(width) = widths.get_mut(col) {
                *width = (*width).max(display_width(doc.cell(row, col)));
            }
        }
    }
    widths
}

/// Sections are laid down in file order, and a span never overwrites one
/// already claimed, so a header adopted by a later block stays with the block
/// that printed it.
fn map_rows_to_sections(doc: &Document, sections: &[Section]) -> RowSections {
    let mut owner: Vec<Option<usize>> = vec![None; doc.row_count()];
    for (index, section) in sections.iter().enumerate() {
        let last = section.last_row.min(owner.len().saturating_sub(1));
        for row in section.first_row..=last {
            if let Some(slot @ None) = owner.get_mut(row) {
                *slot = Some(index);
            }
        }
    }
    RowSections::Measured(owner)
}

pub fn build_model(doc: Document) -> Model {
    let sections: Vec<Section> =
        detect_sections(&doc).into_iter().map(|section| section.analyzed(&doc)).collect();
    let column_width = measure_column_widths(&doc);
    let row_section = map_rows_to_sections(&doc, &sections);
    Model { doc, sections, column_width, row_section }
}

impl Model {
    /// The section covering a document row, absent for a row between them.
    pub fn section_index_for_row(&self, doc_row: usize) -> Option<usize> {
        match &self.row_section {
            RowSections::Measured(owner) => owner.get(doc_row).copied().flatten(),
            RowSections::OneTable => (doc_row < self.doc.row_count()).then_some(0),
        }
    }

    pub fn section_for_row(&self, doc_row: usize) -> Option<&Section> {
        self.sections.get(self.section_index_for_row(doc_row)?)
    }
}

pub fn load_model(path: &str, delimiter: u8) -> Result<Model, String> {
    let bytes = read_file_bytes(path)?;
    Ok(build_model(parse_document(bytes, delimiter, path.to_owned())))
}

pub fn model_from_bytes(bytes: Vec<u8>, delimiter: u8, name: String) -> Model {
    build_model(parse_document(bytes, delimiter, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_global_column_widths_across_sections() {
        let csv = "Title\n\nname,value\nalice,10\nvery_long_name,20000\n";
        let model = model_from_bytes(csv.as_bytes().to_vec(), b',', "<inline>".to_owned());

        assert_eq!(model.column_width.len(), 2);
        assert_eq!(model.column_width[0], "very_long_name".len());
        assert_eq!(model.column_width[1], "value".len().max("20000".len()));
    }

    #[test]
    fn maps_rows_to_sections_and_leaves_gaps_unowned() {
        let csv = "Meta:\nKey,Value\nHost,amd01\n\n\ncol1,col2\n1,2\n3,4\n";
        let model = model_from_bytes(csv.as_bytes().to_vec(), b',', "<inline>".to_owned());

        assert!(model.sections.len() >= 2);
        // Blank separator rows between sections have no owning section.
        assert_eq!(model.section_index_for_row(3), None);
        assert_eq!(model.section_for_row(3), None);
        // Data row in the second section resolves to a valid section.
        let last = model.doc.row_count() - 1;
        let idx = model.section_index_for_row(last).expect("last row belongs to a section");
        assert_eq!(model.section_for_row(last), Some(&model.sections[idx]));
        // Out-of-bounds row returns None.
        assert_eq!(model.section_index_for_row(model.doc.row_count() + 10), None);
    }

    #[test]
    fn one_table_row_sections_covers_all_in_bounds_rows() {
        let csv = "a,b\n1,2\n3,4\n";
        let mut model = model_from_bytes(csv.as_bytes().to_vec(), b',', "<inline>".to_owned());
        model.row_section = RowSections::OneTable;

        for row in 0..model.doc.row_count() {
            assert_eq!(model.section_index_for_row(row), Some(0));
            assert!(model.section_for_row(row).is_some());
        }
        assert_eq!(model.section_index_for_row(model.doc.row_count()), None);
        assert_eq!(model.section_for_row(model.doc.row_count()), None);
    }

    #[test]
    fn load_model_reads_disk_file_and_errors_when_missing() {
        let missing = load_model("/nonexistent/cells-missing-file.csv", b',');
        assert!(missing.is_err());

        let path = std::env::temp_dir()
            .join("cells-model-load-test.csv")
            .to_string_lossy()
            .into_owned();
        std::fs::write(&path, "a,b\n1,2\n").expect("write temp csv");
        let loaded = load_model(&path, b',').expect("load temp csv");
        assert_eq!(loaded.doc.row_count(), 2);
        assert_eq!(loaded.doc.cell(1, 1), "2");
        let _ = std::fs::remove_file(&path);
    }
}
