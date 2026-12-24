//! Parsing, model and view state for `cells`.
//!
//! Pure by construction: this crate has no dependencies, never touches the
//! terminal and knows nothing about Parquet. That seam is why `--dump` and the
//! tests exist, and it keeps rendering a pure function of the model plus the
//! view state.

pub mod document;
pub mod dump;
pub mod edit;
#[cfg(test)]
mod fixture;
pub mod model;
pub mod schema;
pub mod section;
pub mod theme;
pub mod tokenizer;
pub mod types;
pub mod view;
pub mod workbook;
