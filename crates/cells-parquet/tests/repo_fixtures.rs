//! Integration tests exercising the checked-in CSV and Parquet sample files in
//! `tests/fixtures/`.

use cells_core::dump::dump_model;
use cells_core::edit::Edits;
use cells_core::model::load_model;
use cells_core::schema::Compression;
use cells_core::types::CellAddress;
use cells_core::view::CellRange;
use cells_parquet::{
    WINDOW_ROWS, decode_window, find_in_file, load_any_model, looks_like_parquet, measure_range,
    write_model_as,
};

fn fixture(name: &str) -> String {
    format!("{}/../../tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn benchmarks_csv_splits_into_metadata_summary_and_detail_sections() {
    let model = load_model(&fixture("benchmarks.csv"), b',').expect("load benchmarks.csv");
    assert!(model.sections.len() >= 3);
    let dump = dump_model(&model);
    assert!(dump.contains("benchmarks.csv"));
    assert!(dump.contains("Avg_ms"));
    assert!(dump.contains("range 1.75..12.45"));
}

#[test]
fn quoted_unicode_csv_preserves_multiline_quotes_and_utf8() {
    let model = load_model(&fixture("quoted_unicode.csv"), b',').expect("load quoted_unicode.csv");
    assert_eq!(model.doc.row_count(), 5);
    assert_eq!(model.doc.cell(0, 3), "Latency (ms)");
    assert_eq!(model.doc.cell(1, 0), "Alvarez, Sofía");
    assert_eq!(model.doc.cell(1, 1), "Lead \"Systems\" Engineer");
    assert_eq!(model.doc.cell(1, 2), "Line one\nLine two");
    assert_eq!(model.doc.cell(2, 0), "Tanaka, 健太");
    assert_eq!(model.doc.cell(3, 2), "");
    // Multiline cell on row 1 pushes row 2 down to physical line 4.
    assert_eq!(model.doc.line(2), 4);
}

#[test]
fn semicolon_sales_csv_parses_with_semicolon_delimiter() {
    let model =
        load_model(&fixture("semicolon_sales.csv"), b';').expect("load semicolon_sales.csv");
    assert_eq!(model.doc.row_count(), 5);
    assert_eq!(model.doc.max_field_count, 5);
    assert_eq!(model.doc.cell(0, 0), "Region");
    assert_eq!(model.doc.cell(1, 1), "/releases/v2/eu.tar.gz");
    assert_eq!(model.doc.cell(1, 3), "-4.50");
    assert_eq!(model.doc.cell(2, 4), "39810.00");
}

#[test]
fn benchmarks_parquet_loads_and_roundtrips_to_csv_and_parquet() {
    let path = fixture("benchmarks.parquet");
    assert!(looks_like_parquet(&path));
    let sheet = load_any_model(&path, b',').expect("load benchmarks.parquet");
    assert_eq!(sheet.model.doc.row_count(), 6);
    assert_eq!(sheet.model.doc.cell(0, 0), "benchmark");
    assert_eq!(sheet.model.doc.cell(1, 0), "matrix_mul");
    assert_eq!(sheet.model.doc.cell(5, 5), "false");

    let csv_out = std::env::temp_dir()
        .join("cells-repo-fixture-benchmarks.csv")
        .to_string_lossy()
        .into_owned();
    write_model_as(
        &csv_out,
        &sheet.model,
        &Edits::default(),
        sheet.schema.as_ref(),
        Compression::Snappy,
    )
    .expect("export parquet to csv");
    let reloaded = load_model(&csv_out, b',').expect("reload exported csv");
    assert_eq!(reloaded.doc.row_count(), 6);
    assert_eq!(reloaded.doc.cell(1, 0), "matrix_mul");
    let _ = std::fs::remove_file(&csv_out);
}

#[test]
fn all_types_parquet_decodes_primitives_nulls_and_special_floats() {
    let path = fixture("all_types.parquet");
    let sheet = load_any_model(&path, b',').expect("load all_types.parquet");
    assert_eq!(sheet.model.doc.row_count(), 4);
    assert_eq!(sheet.model.doc.max_field_count, 12);
    assert_eq!(sheet.model.doc.cell(1, 0), "true");
    assert_eq!(sheet.model.doc.cell(1, 1), "-8");
    assert_eq!(sheet.model.doc.cell(2, 10), "NaN");
    assert_eq!(sheet.model.doc.cell(3, 10), "inf");
    assert_eq!(sheet.model.doc.cell(3, 0), "");
    assert_eq!(sheet.model.doc.cell(1, 11), "alpha, one");
    assert_eq!(sheet.model.doc.cell(2, 11), "beta \"quoted\"");
}

#[test]
fn list_columns_parquet_decodes_lists_empty_lists_and_null_lists() {
    let path = fixture("list_columns.parquet");
    let sheet = load_any_model(&path, b',').expect("load list_columns.parquet");
    assert_eq!(sheet.model.doc.row_count(), 5);
    assert_eq!(sheet.model.doc.cell(1, 1), "[10,20,30]");
    assert_eq!(sheet.model.doc.cell(1, 2), "[0.25,0.75]");
    assert_eq!(sheet.model.doc.cell(2, 1), "[]");
    assert_eq!(sheet.model.doc.cell(2, 2), "[]");
    assert_eq!(sheet.model.doc.cell(3, 1), "[40,50]");
    assert_eq!(sheet.model.doc.cell(4, 1), "");
    assert_eq!(sheet.model.doc.cell(4, 2), "");
}

#[test]
fn large_window_parquet_supports_lazy_windows_streaming_search_and_totals() {
    let path = fixture("large_window.parquet");
    let sheet = load_any_model(&path, b',').expect("load large_window.parquet");
    let schema = sheet.schema.as_ref().expect("parquet schema present");

    // 1 header row + 2000 data rows, lazily windowed.
    assert_eq!(sheet.model.doc.row_count(), 2001);
    assert!(sheet.model.doc.row_count() > WINDOW_ROWS);

    // Decode a window deep in the file.
    let window = decode_window(&path, schema, 1500, 10).expect("decode deep window");
    assert_eq!(window.first_row, 1500);

    // Full-file search finds a row past the initial window.
    let hit = find_in_file(
        &sheet.model,
        &Edits::default(),
        schema,
        "item-1999",
        CellAddress { col: 0, row: 0 },
        1,
        true,
    )
    .expect("search succeeds");
    assert_eq!(hit, Some(CellAddress { col: 1, row: 1999 }));

    // Streaming totals over all 2000 ids: sum(1..=2000) = 2_001_000.
    let totals = measure_range(
        &sheet.model,
        &Edits::default(),
        schema,
        &CellRange { first_row: 1, last_row: 2000, first_col: 0, last_col: 0 },
    )
    .expect("measure_range succeeds")
    .expect("range has numbers");
    assert_eq!(totals.count, 2000);
    assert!((totals.sum - 2_001_000.0).abs() < 1e-6);
}
