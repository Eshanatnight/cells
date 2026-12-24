//! Test-only access to the sample reports in `tests/fixtures`.
//!
//! Sections are addressed by title rather than by index so that adding a
//! heuristic does not require renumbering every expectation.

use crate::model::{Model, load_model, model_from_bytes};
use crate::section::Section;

pub(crate) fn fixture_path(name: &str) -> String {
    format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

pub(crate) fn load_fixture(name: &str) -> Model {
    let path = fixture_path(name);
    load_model(&path, b',').unwrap_or_else(|error| panic!("{error}"))
}

pub(crate) fn parse_csv(text: &str) -> Model {
    model_from_bytes(text.as_bytes().to_vec(), b',', "<inline>".to_owned())
}

pub(crate) fn section_named<'a>(model: &'a Model, title: &str) -> &'a Section {
    model
        .sections
        .iter()
        .find(|section| section.label(&model.doc) == title)
        .unwrap_or_else(|| panic!("no section titled \"{title}\""))
}

pub(crate) fn cell_text<'a>(
    model: &'a Model,
    section: &Section,
    row: usize,
    col: usize,
) -> &'a str {
    section.rows.get(row).map_or("", |doc_row| model.doc.cell(doc_row, col))
}
