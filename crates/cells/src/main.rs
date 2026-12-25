//! The `cells` binary: argument parsing, rendering and the event loop.

mod app;
mod render;

use std::env;
use std::io::{self, Write as _};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use cells_core::dump::{dump_model, dump_section_head, dump_section_rows};
use cells_core::edit::Edits;
use cells_core::schema::{Compression, parse_compression};
use cells_core::theme::{
    ColorSupport, color_forbidden, default_theme, detect_color_support,
};
use cells_core::types::format_byte_size;
use cells_core::workbook::make_workbook;
use cells_parquet::{
    SheetLoad, file_byte_size, load_any_model, stream_section_rows, write_model_as,
};

use crate::app::{StartUp, render_snapshot, run_app};

const USAGE: &str = "\
cells - an Excel-like terminal spreadsheet for non-standard CSV

usage: cells [options] <file.csv|file.parquet>...

options:
  --section N         open at section N of the first file
  --select A1:B9      open with that cell or block selected
  --dump              print the parsed model of every file and exit
  --dump-section N    print every cell of section N and exit
  --snapshot WxH      draw one frame at that size and exit
  --convert <out>     write the first file to <out> and exit; the
                      format follows the name, as :w does
  --compression <c>   snappy, zstd or none for a Parquet write,
                      default snappy
  --delimiter <c>     field delimiter, default ','
  --no-color          render without colour
  -h, --help          show this help

Several files open as tabs: { and } step between them, 1-9 jump
straight to one, and each keeps its own cursor.

Press i to type into a cell, u to undo and :w to write. Saving a CSV
leaves every byte you did not touch exactly as it was.

A Parquet file opens as the sheet it would have been, without being
read into memory, and :w writes it back with the types it came with.
Rows arrive as you scroll to them, so how long a file takes to open
follows how many columns it has rather than how many rows.

:w out.parquet on a CSV converts it,
which needs one table with a header row and the same number of fields
on every line; anything else is refused and says why.
";

#[derive(Debug, Default)]
struct Options {
    paths: Vec<String>,
    delimiter: u8,
    dump: bool,
    dump_section: Option<usize>,
    snapshot: Option<String>,
    convert: Option<String>,
    compression: Compression,
    section: usize,
    select: String,
    no_color: bool,
    help: bool,
}

/// Parses "120x40" into a terminal geometry.
fn parse_geometry(text: &str) -> Option<(u16, u16)> {
    let (width, height) = text.split_once('x')?;
    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
}

fn parse_arguments(args: &[String]) -> Result<Options> {
    let mut options = Options { delimiter: b',', ..Options::default() };
    let mut rest = args.iter();
    while let Some(argument) = rest.next() {
        let mut value = |flag: &str| -> Result<String> {
            rest.next().cloned().with_context(|| format!("{flag} needs a value"))
        };
        match argument.as_str() {
            "-h" | "--help" => options.help = true,
            "--dump" => options.dump = true,
            "--no-color" => options.no_color = true,
            "--dump-section" => {
                let text = value("--dump-section")?;
                options.dump_section =
                    Some(text.parse().context("--dump-section expects a number")?);
            }
            "--section" => {
                let text = value("--section")?;
                options.section = text.parse().context("--section expects a number")?;
            }
            "--select" => options.select = value("--select")?,
            "--snapshot" => options.snapshot = Some(value("--snapshot")?),
            "--convert" => options.convert = Some(value("--convert")?),
            "--compression" => {
                let text = value("--compression")?;
                options.compression = parse_compression(&text)
                    .with_context(|| format!("unknown compression {text}"))?;
            }
            "--delimiter" => {
                let text = value("--delimiter")?;
                options.delimiter = *text
                    .as_bytes()
                    .first()
                    .context("--delimiter expects a character")?;
            }
            other if other.starts_with('-') && other.len() > 1 => {
                bail!("unknown option {other}")
            }
            other => options.paths.push(other.to_owned()),
        }
    }
    if !options.help && options.paths.is_empty() {
        bail!("expected a file");
    }
    Ok(options)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let options = match parse_arguments(&args) {
        Ok(options) => options,
        Err(failure) => {
            eprintln!("cells: {failure:#}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if options.help {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("cells: {failure:#}");
            ExitCode::FAILURE
        }
    }
}

/// Every cell of one section.
///
/// A sheet holding all of its rows prints them from the document. One holding a
/// window streams them off its file instead, straight to stdout: a
/// twelve-million-row listing is a gigabyte of text, and the point of this
/// rewrite is that nothing has to hold that.
fn dump_section(sheet: &SheetLoad, index: usize) -> Result<()> {
    let model = &sheet.model;
    let head = dump_section_head(model, index);
    let streamed = head
        .as_ref()
        .zip(model.sections.get(index))
        .zip(sheet.schema.as_ref())
        .filter(|_| model.doc.columns().is_some());

    let Some(((head, section), schema)) = streamed else {
        print!("{}", dump_section_rows(model, index));
        return Ok(());
    };
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    write!(out, "{head}")?;
    stream_section_rows(&mut out, model, &Edits::default(), schema, section)?;
    out.flush()?;
    Ok(())
}

fn run(options: &Options) -> Result<()> {
    // The file the viewer opens on is parsed now. The rest wait until they are
    // first visited, so naming a dozen reports costs the startup of the one you
    // read first. Every path is still checked before the viewer opens.
    for path in &options.paths {
        if let Err(failure) = std::fs::File::open(path) {
            bail!("{path}: {failure}");
        }
    }
    let Some(first) = options.paths.first() else { bail!("expected a file") };
    let sheet = load_any_model(first, options.delimiter)?;

    if let Some(target) = &options.convert {
        // Nothing has been typed into a file the viewer never opened, so the
        // overlay a convert writes through is empty by construction.
        write_model_as(
            target,
            &sheet.model,
            &Edits::default(),
            sheet.schema.as_ref(),
            options.compression,
        )?;
        println!(
            "{target} written, {}",
            format_byte_size(file_byte_size(target).unwrap_or(0))
        );
        return Ok(());
    }
    if let Some(index) = options.dump_section {
        return dump_section(&sheet, index);
    }
    if options.dump {
        // Every file, each headed by its own path, because a dump is how you
        // find out what the heuristics made of a set of reports.
        print!("{}", dump_model(&sheet.model));
        for path in options.paths.iter().skip(1) {
            print!("{}", dump_model(&load_any_model(path, options.delimiter)?.model));
        }
        return Ok(());
    }

    let support = if options.no_color || color_forbidden() {
        ColorSupport::None
    } else {
        let detected = detect_color_support();
        // A snapshot is meant to be read somewhere other than the terminal that
        // produced it, so it keeps colour even when this terminal has none.
        if options.snapshot.is_some() && detected == ColorSupport::None {
            ColorSupport::TrueColor
        } else {
            detected
        }
    };
    let theme = default_theme(support);
    let start = StartUp { section: options.section, select: options.select.clone() };

    let book = make_workbook(options.paths.clone());
    let mut book = book.put_sheet_model(0, sheet.model, sheet.schema);
    book.delimiter = options.delimiter;
    book.compression = options.compression;

    if let Some(geometry) = &options.snapshot {
        let Some((width, height)) = parse_geometry(geometry) else {
            bail!("--snapshot expects a size such as 140x40");
        };
        let frame = render_snapshot(book, &theme, &start, width, height);
        io::stdout().write_all(&frame)?;
        return Ok(());
    }

    run_app(book, &theme, &start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|&item| item.to_owned()).collect()
    }

    #[test]
    fn parse_geometry_accepts_valid_dimensions_and_rejects_malformed() {
        assert_eq!(parse_geometry("120x40"), Some((120, 40)));
        assert_eq!(parse_geometry(" 80 x 24 "), Some((80, 24)));
        assert_eq!(parse_geometry("120"), None);
        assert_eq!(parse_geometry("ax40"), None);
        assert_eq!(parse_geometry("120xb"), None);
        assert_eq!(parse_geometry("-1x40"), None);
        assert_eq!(parse_geometry("120x40x2"), None);
        assert_eq!(parse_geometry(""), None);
    }

    #[test]
    fn parse_arguments_handles_help_and_requires_file_otherwise() {
        let help = parse_arguments(&args(&["--help"])).expect("help succeeds without file");
        assert!(help.help);
        assert_eq!(help.paths, Vec::<String>::new());

        let short_help = parse_arguments(&args(&["-h"])).expect("-h succeeds");
        assert!(short_help.help);

        let empty = parse_arguments(&args(&[]));
        assert!(empty.is_err());
    }

    #[test]
    fn parse_arguments_parses_all_flags_and_multiple_files() {
        let parsed = parse_arguments(&args(&[
            "--dump",
            "--no-color",
            "--dump-section",
            "2",
            "--section",
            "3",
            "--select",
            "B2:D5",
            "--snapshot",
            "100x30",
            "--convert",
            "out.parquet",
            "--compression",
            "zstd",
            "--delimiter",
            ";",
            "first.csv",
            "second.csv",
        ]))
        .expect("valid flags parse");

        assert!(parsed.dump);
        assert!(parsed.no_color);
        assert_eq!(parsed.dump_section, Some(2));
        assert_eq!(parsed.section, 3);
        assert_eq!(parsed.select, "B2:D5");
        assert_eq!(parsed.snapshot.as_deref(), Some("100x30"));
        assert_eq!(parsed.convert.as_deref(), Some("out.parquet"));
        assert_eq!(parsed.compression, Compression::Zstd);
        assert_eq!(parsed.delimiter, b';');
        assert_eq!(parsed.paths, vec!["first.csv", "second.csv"]);
    }

    #[test]
    fn parse_arguments_rejects_bad_flags_and_missing_values() {
        assert!(parse_arguments(&args(&["--unknown", "a.csv"])).is_err());
        assert!(parse_arguments(&args(&["--section"])).is_err());
        assert!(parse_arguments(&args(&["--section", "abc", "a.csv"])).is_err());
        assert!(parse_arguments(&args(&["--dump-section", "nope", "a.csv"])).is_err());
        assert!(parse_arguments(&args(&["--compression", "lz4", "a.csv"])).is_err());
        assert!(parse_arguments(&args(&["--delimiter", "", "a.csv"])).is_err());
        assert!(parse_arguments(&args(&["--select"])).is_err());
        assert!(parse_arguments(&args(&["--snapshot"])).is_err());
        assert!(parse_arguments(&args(&["--convert"])).is_err());
    }
}
