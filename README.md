# cells

A terminal spreadsheet for CSV files that are not really CSV files.

Profilers, benchmark harnesses and system tools all like to emit a "CSV report"
that is actually a stack of unrelated tables glued together with blank lines,
banner text, key/value metadata and headers that repeat. `cells` opens one the
way a spreadsheet does: the whole file at once, one grid, rows numbered by line
and columns lettered from A. Nothing is hidden behind a mode and nothing has to
be selected before it can be read.

What it adds over a plain grid is what it works out about the file. It finds the
blocks a reader sees, and uses them to scale the heatmap and to give `[` and `]`
somewhere to jump — but it never rearranges the file to do it. Text runs on over
the empty cells to its right, numbers sit right-aligned in their own column, and
the cell under the cursor is spelled out in full along the bottom.

Select a block and that same line counts it, totals it and averages it. Press `c`
and you have the total of the column you are looking at, bounded by the table it
belongs to.

Press `i` and you can type into a cell. Saving leaves every byte you did not
touch exactly as it was, so editing one number in a 176-line report gives you a
one-line diff.

Parquet files open the same way, as the CSV they would have been, and `:w`
writes them back with the types they came with. Naming a file is how it gets
converted: `:w out.parquet`.


## Build

Needs a Rust toolchain, edition 2024, and nothing else.

```bash
cargo build --release
./target/release/cells report.csv
```

`cargo test` runs everything. `cargo test -p cells-core` runs the tests for the
pure core, which builds neither Parquet nor the terminal.

The Parquet files cells writes are also checked against pyarrow, which is the
only way to find out whether they are readable by something that is not cells.
That needs [uv][uv] on the path and nothing else:

```bash
uv run tests/parquet_interop.py ./target/debug/cells
```

`cargo clippy --workspace --all-targets` is deliberately hard to please: it
denies `pedantic`, `nursery` and `cargo` as whole groups, plus a hand-picked set
out of `restriction` that spells out the rules in [AGENTS.md](AGENTS.md).

## Usage

```
cells [options] <file.csv|file.parquet>...

  --section N         open at section N of the first file
  --select A1:B9      open with that cell or block selected
  --dump              print the parsed model of every file and exit
  --dump-section N    print every cell of section N and exit
  --snapshot WxH      draw one frame at that size and exit
  --convert <out>     write the first file to <out> and exit; the format
                      follows the name, as :w does
  --compression <c>   snappy, zstd or none for a Parquet write, default snappy
  --delimiter <c>     field delimiter, default ','
  --no-color          render without colour
  -h, --help          show this help
```

Because the blocks are no longer visible as pages, `--dump` is how you see what
the heuristics decided about a new file, and it covers every file you name:

```
$ cells report.csv --dump
[14] Function Detail Data
    kind table  lines 95-172  rows 60  cols 5  header line 96
      A  Function                     text    width  22
      B  File                         path    width  48
      C  Line                         number  width   4  range 32..160
      D  SourceCode                   text    width  69
      E  CPU_TIME (seconds)           number  width  18  range 0.01..10.82
```

`--snapshot 140x40` renders a single frame to stdout, which is handy for
screenshots, for scripting, and for looking at the layout over SSH or in CI.

## Keys

| | |
|---|---|
| arrows or `h` `j` `k` `l` | move the cursor |
| `PgUp` `PgDn` | page up and down |
| `Home` `End` | first / last column of the row |
| `<` `>` | first / last cell of the sheet |
| `g` | go to `C4`, or select `C4:E9` |
| `[` `]` | previous / next block of the file |
| `{` `}` | previous / next open file |
| `1` … `9` | go straight to that open file |
| `v` | start selecting; move to extend, `Esc` to drop |
| shift + arrows | extend the selection |
| ctrl + shift + arrow | extend to the end of the run |
| `c` | select this column, bounded by this block |
| ctrl + `a` | select the whole sheet |
| `/` then `n` `N` | search, next match, previous match |
| `Esc` | clear the help, the selection, the search or the prompt, one layer at a time |
| `H` | heatmap tint on numeric columns |
| `i` | type into this cell, keeping what is there |
| `R` | type into this cell, replacing what is there |
| `x` | empty this cell, or every cell of the selection |
| `u`, ctrl + `r` | undo, redo |
| `:w` `:q` `:wq` | write, quit, both; add `!` to force |
| `?` | help overlay |
| `q` | quit |

The mouse works too: click a cell to move there, drag or shift-click to select a
block, click a column letter or a row number to take the whole of it, and scroll
with the wheel.

Shift-arrows arrive as escape sequences that not every terminal sends, which is
why `v` exists: it holds the anchor open so ordinary movement extends the block,
and it works everywhere.

## Several files

Name more than one and each opens as its own sheet, listed along a strip under the
title and numbered for the digit that reaches it:

`{` and `}` step between them and wrap around, the way `[` and `]` do over the
blocks inside one file. Each file keeps its own cursor, scroll and selection, so
switching away and back returns to the cell you were reading. It keeps its own
column widths and heat scale too, which is why the files stay separate sheets
rather than one stacked grid. What you are searching for and whether the heat is on
are shared,
because they describe how you are reading rather than any one file: `}` then `n`
picks the hunt up in the next file.

A file is parsed when you first visit it, so naming a dozen reports costs the
startup of the one you read first. Every path is still checked before the viewer
opens, so a typo is reported straight away rather than four tabs later, and a file
that turns out to be unreadable leaves you where you were with the reason on the
prompt line.

One `--delimiter` covers the whole set. The strip gives up its directories and
then elides its far ends, always keeping the file you are on visible, when the
terminal is too narrow to hold every name. With a single file nothing changes at
all: no strip, and the grid keeps the row it would have cost.

## Totals

Selecting anything replaces the cell value along the bottom with what the block
adds up to:

Cells that are not numbers are skipped rather than counted as zero, so a block
that takes in a header row, a column of function names or the blank line between
two tables still averages the numbers it actually found. `count` is the count of
those numbers, which is what keeps it honest against the sum beside it. A block
holding no numbers at all says so instead of reporting five zeroes. Min and max
are the first to go when the terminal is too narrow to hold all five.

A total is exact at the scale its inputs were written at, so it is printed there:
sixty four-place times add up to `51.3`, not to `51.299999999999997`. The
summation is compensated, so that stays true over a long column rather than
merely looking true over a short one. An average is not exact at that scale — it
carries more precision than any of its inputs — so it gets six significant
figures instead, which is the difference between a column of whole numbers
averaging `79.0588` and rounding away to `79`.

## Writing

`i` types into the cell under the cursor, keeping what it already holds; `R`
starts from nothing; `x` empties it, or empties every cell of a selection in one
go. Inside insert mode the left and right arrows, `Home` and `End` move the
caret, `ctrl + w` takes back a word and `ctrl + u` the whole line.

Getting out follows vim rather than a spreadsheet: `Esc` **keeps** what you
typed and returns to normal mode on the same cell. `Enter` keeps it and moves
down, `Tab` moves right, shift-`Tab` left, and the up and down arrows keep it
and move that way, so entering a column is type, down, type. `u` is the way
back, and `ctrl + r` forward again.

Nothing reaches the disk until you ask. `:w` writes, `:w other.csv` writes a
copy and leaves this file where it was, `:q` quits, `:wq` does both, and `!` on
any of them forces it through. Plain `q` refuses to quit while anything is
unsaved and names the file. A file with unsaved changes carries a `+` in the
title bar and in the tab strip.

Two things `:w` will not do quietly. It refuses when the file has changed on
disk since you opened it — profiler output has a habit of being regenerated
while you are reading it — and it refuses to write over a file you named that
already exists. `:w!` overrides either. The write itself goes to a temporary
file beside the target and is renamed over it, keeping the original's
permissions, so a write that fails part way through cannot cost you the file you
were reading.

### What a save does to the bytes

This is about CSV. A Parquet file has no bytes to leave alone — re-encoding
moves every offset in its footer — so there the promise is one notch weaker and
one notch more useful: every *value* you did not touch is written back exactly
as it came. See [Parquet](#parquet).

The parser keeps the file's own bytes alongside the cells it unescaped from
them, and a save copies every cell you did not touch straight through. That is
not a nicety: this format cannot survive being written back out from its parsed
form. uProf's `"CPU_TIME" (seconds)` is one cell holding a quoted run and a bare
one, which reads as `CPU_TIME (seconds)`, and anything reconstructing it from
the value alone would write `"CPU_TIME (seconds)"`. Same value, different bytes,
on every such cell in the file. Copying instead of rewriting means the only
bytes that move are the ones behind the cell you edited — not the rest of its
line, not its CRLF endings, not whether it ended in a newline.

The cell you do edit is written in its plainest form: quotes appear only when
the value contains the delimiter, a quote or a newline, and quotes inside are
doubled. So retyping a cell that was quoted for no reason drops the quotes. A
row shorter than the column you type into grows delimiters to reach it, which is
the only way a row's length ever changes. Rows themselves cannot be added or
removed yet.

A committed cell is not written into the file. What a cell holds is the file
read through the changes made to it, and those are just the history — the
records the session has run through, folded together with the later write to a
cell winning. So committing is pushing one entry, and undo is stepping back
past one: there is nothing to keep in step because there is never a second
copy of the answer. An edit therefore costs the same on a report and on twelve
million rows, and the bytes are only assembled once, at `:w`.

Column widths follow the same rule from both ends. The file's own measurement
is the floor and what has been typed since widens it, so a column always fits
what you just entered. The one thing it will not do is narrow: shorten the
file's longest cell in a column and the column stays as wide as that cell was
until the file is reopened. Rescanning the column to reclaim those few spaces
would cost exactly what not rebuilding buys, and a column that stays slightly
wide is invisible. The heat scale is the range the file was measured at, so a
value typed past either end lands at that end rather than redrawing the scale
and darkening every other cell in the column.

Undo is a list of the cells a change wrote, so a session's history costs the
text it changed rather than a copy of the file per step.

Whether a file counts as modified is worked out rather than remembered: it is
dirty when its history stands somewhere other than where it stood at the last
write. Undo back to that point and it is genuinely clean again.

## Parquet

A `.parquet` file opens as the sheet it would have been. The column names become
row 1, the values become cells, and everything else — the grid, the sections,
the heatmap, the totals, insert mode, undo — works on it without knowing where
it came from. Files are recognised by their leading `PAR1` rather than by their
name.

`:w` writes it back with the types it arrived with, so a `DOUBLE` column of
whole numbers is still a `DOUBLE` afterwards. Only the types are kept aside;
the names live in the header row like any other cell, which means renaming a
column is an ordinary edit. A value its column cannot hold stops the write and
says which cell: `C3: column calls is INT64, and cannot hold many`.

Which format a save writes is decided by what the target is called, and that is
also how a file is converted. `:w out.parquet` on a CSV converts it,
`:w out.csv` on a Parquet sheet exports it, and `--convert` does either without
opening the viewer:

```bash
cells --convert measurements.parquet measurements.csv
cells --convert measurements.csv measurements.parquet
```

**What it refuses, and why.** Every value is carried as text, so anything with
no exact text form is turned away at the door rather than quietly approximated.
That means `BOOLEAN`, every fixed-width integer — `INT8`, `INT16`, `INT32`,
`INT64` and the four unsigned widths `UINT8`, `UINT16`, `UINT32` and `UINT64` —
`FLOAT`, `DOUBLE` and UTF-8 strings, large and ordinary, are read; decimals,
timestamps, binary, structs and maps are not, and the refusal names the type. Floating point is written shortest-round-trip, so a column nobody
touched reads back bit for bit, and that includes `NaN` and the infinities: a
profiler writes them wherever a counter had nothing to report, and a column that
holds one still has to be saveable. They are turned away in one place only —
deciding a column's type from its cells, where a single cell spelled `nan` would
otherwise make a column of words a `DOUBLE`. Integers are carried through as
`i128` and
narrowed to their column where they are written, because no 64-bit type spans
both `i64::MIN` and `u64::MAX` and a `ts_ns` column past the signed range must
still read back digit for digit.

A `LIST` or `LARGE_LIST` of any of those is read too, spelled the way a reader
would write it down: `[3189236,3189300]` is the two numbers, `[]` is the empty
list, and an empty cell is the null that was never a list at all. Each element
is spelled by the code that spells a column of them, so a `DOUBLE` inside a list
is shortest-round-trip like any other and a `UINT64` past the signed range keeps
its digits. Nothing else about the column changes: it is text as far as the grid
is concerned, so `[1,2]` is one cell and not two, it shades no heatmap and adds
up to nothing. `:w` writes it back with the offset width it arrived with, since
a `LARGE_LIST` that came back a `LIST` would be a column changed by being looked
at. A list of strings is refused — a comma inside an element would need a
quoting rule invented for the inside of a cell — and so is a list of lists,
whose elements are not values.

That reasoning does not actually justify everything that is refused. A `DECIMAL`
is a scaled integer and has an exact text form by construction, so the rule as
written would admit it; it stays refused because the port that moved this to
arrow-rs was not the moment to change what the program accepts. Binary, a struct
and a map genuinely have no text form, and timestamps are arguable.

A null and an empty string are the same empty cell once a column is text. In a
number or a boolean column that costs nothing — empty is not one of their
values, so the empty cell is the null and nothing else — but in a string column
the two become indistinguishable, so a file holding one is refused. The check
comes off the footer statistics where they exist and off the decoded column
where they do not.

A null *inside* a list is the same problem one level down. A null has no text, so
a list holding one and nothing else would be spelled `[]` — which is already the
empty list, and a different cell. A file whose lists hold one is refused, and
typing `[1,]` into a list column is refused for the same reason. The footer
cannot answer this one, because the nulls it counts for a list column are the
column's own and its elements' together, so it is asked of the decoded column in
the pass that opening the file already makes.

**The file is not read in.** Opening a Parquet sheet reads its footer, measures
how wide each column draws and what range each covers, and stops. The cells
arrive a window of a few hundred rows at a time, decoded as you scroll to them
and replaced rather than accumulated, so what a sheet costs to hold does not
depend on how large the file is. A save streams the same file back out with the
typed cells put in as they pass, and `/`, `n`, `N` and the totals of a
selection stream it too rather than answering from whatever happens to be
decoded — a search that only covered the resident window would give a quiet
wrong answer rather than a slow one. The exception is the search preview while
you are still typing, which looks only at what is on hand so the cursor can
track each keystroke; Enter settles it against the file.

None of it is a cache. The decoded window, the totals of a selection and the
overlay of typed cells are all state the event loop carries from one turn to
the next, which is the same fold everything else in the program is. Nothing
fills up behind anyone's back and nothing can go stale, because each is keyed
on everything that decides it.

This used to spell the whole table out as CSV and tokenize it straight back. On
a 91 MB file of 12.8M rows that was 43 seconds and 5.8 GB, of which reading
Parquet was about four percent: the rest went on a `String` per cell on the way
out, a tokenizer pass on the way back in, twenty bytes of per-cell bookkeeping,
and holding the text twice. The same file now opens in 4.6 seconds and 18 MB.

Almost all of what is left is the one pass that has to look at the data. The
footer knows a column's type and its bounds but not how long its values spell,
and for a string column it knows nothing about length at all. An integer column
is answered from its two extremes, since an integer's text length grows with
its magnitude. A float's does not — `0.1` is three characters and
`0.30000000000000004` is nineteen — so a float column is the one thing that
must be spelled value by value, and a file of them is the slow case.

**Converting needs a real table.** A Parquet file has room for exactly one
schema, and the reports cells was built to read are a stack of unrelated tables
glued together — `report.csv` holds sixteen. So conversion asks for one
rectangular block: no blank rows, the same number of fields on every line, and a
first row of unique non-empty names to take the columns from. Anything else is
refused for the specific reason it failed, whether that is
`line 3 has 2 fields where the header has 3` or `column B has no name`. Column
types are then read off the cells: all integers gives `INT64`, or `UINT64` where
they run past what a signed 64 holds, all numbers `DOUBLE`, all `true`/`false`
`BOOLEAN`, and anything mixed is a string column, which is what pandas and
DuckDB would each say too. The narrow unsigned widths are never inferred; they
only arrive from a file that declared them.

## What it does with a messy file

**Cells are not plain CSV.** A single cell may mix quoted and bare runs, which is
how `"CPU_TIME" (seconds)` is written; a strict RFC 4180 reader mangles it. Rows
have different widths, trailing empty cells are meaningful, and quotes may contain
delimiters, colons and newlines. This is the layer everything else sits on, and
it is what lets the grid be an honest picture of the bytes on disk.

**Sections are found, not shown.** Blank lines split the file into blocks, and
each block is read structurally. A row with one non-empty cell is a banner. A row
whose first cell ends in `:` is a key, unless the rows beneath it are indented
into the second column, in which case it is a heading. A row with no numbers
whose width matches the rows below it is a header. None of this moves a single
cell: it decides how the heatmap is scaled and where `[` and `]` land.

**Repeated headers merge.** A uProf hotspot report prints
`Function,File,Line,SourceCode,"CPU_TIME"` once per hot function. Those blocks
count as one section of 60 rows, which is what puts every one of those rows on a
single heat scale, so the function that actually costs 10.82 seconds is the one
that glows rather than each block topping out against itself.

**Nothing is filled in.** Detail rows abbreviate: `"LU_factor"` appears once and
the rows that belong to it leave the cell empty. They are drawn empty, on the
line they were written on, directly under the row that names them.

## Colors

One truecolor dark palette, degrading automatically to the 16 ANSI colors and then
to no color at all, based on `NO_COLOR`, `COLORTERM` and `TERM`.

Emerald on near-black. Emerald owns the chrome — the cursor cell, the badges, the
active gutters — which leaves hue free to carry meaning in the cells themselves.
Each cell is read on its own rather than taking its type from the column it
happens to sit in, because a column letter now spans the whole file: numbers are
gold and right-aligned, filesystem paths are teal, anything ending in a colon is
a metadata key and goes sage.

Numeric columns carry an emerald density tint: the darker the cell, the smaller
the value. It is scaled per column within each detected block, which is the whole
reason the blocks are detected at all — column B holds a thread ID of 708524 and
a run of 0.01-second times, and one shared scale would flatten every one of those
times to black. It stays dark all the way up so the gold stays readable on top.
Search hits go magenta, deliberately foreign to the rest of the palette so a hit
can never be mistaken for a value. The cursor row and column are shaded, and the
row-number and column-letter gutters highlight to give the crosshair, widening to
span a selection when there is one.

A selected block takes a flat tint that is drawn over the heat rather than under
it. At the moment you are selecting, which cells are included matters more than
how large each one is, and `Esc` brings the heat straight back. The cursor keeps
its own accent inside the block so you can still see where movement continues
from.

## Layout

Columns are auto-fitted across the whole file, not resizable. No column may exceed
a fifth of the grid, so one 48-character path cannot push the numbers off screen,
and whatever space is left over goes to whichever columns are still truncated.

A cell too wide for its column runs on over the empty cells to its right, which is
what makes a banner alone on its row readable in a grid sized for the table
underneath it. Only text runs on: a number belongs against the right edge of its
own column, and moving it would file it under the wrong letter. The run also stops
short of the cursor, so a banner can never cover the one cell that has to stay
visible.

The full, untruncated value of the selected cell is always in the status bar,
which is why no column ever needs widening. That is also the space the totals
borrow, since the full value of a block of cells was never a meaningful thing to
show.

## Structure

`cells-core` holds the parsing, the model and the view state. Its
`[dependencies]` table is empty and stays empty, which is the seam: it is why
`--dump` and the unit tests exist at all, and it keeps rendering a pure function
of the model plus the state. Parquet is kept out of it behind the same kind of
seam, and so is the terminal.

```
crates/cells-core/     tokenizer  document  types  section  model  view  edit
                       workbook  theme  dump  schema, with their tests beside
                       them. No dependencies at all.
crates/cells-parquet/  the arrow-rs half: reads a table and writes one back
crates/cells/          the ratatui half: render.rs / app.rs / main.rs
tests/fixtures/        the sample reports and Parquet files the tests read
```

The Parquet fixtures are written by pyarrow, not by cells, and
`tests/generate_parquet.py` records how. A fixture produced by the code under
test would prove only that the reader and the writer agree with each other,
which is the one bug that would ship files nothing else can open.

Both Python scripts carry their dependency in their own [PEP 723][pep723] header
and are run with [uv][uv], so neither needs an environment prepared for it:

```bash
uv run tests/generate_parquet.py     # rewrite the fixtures
uv run tests/parquet_interop.py ./target/debug/cells
```

[pep723]: https://peps.python.org/pep-0723/
[uv]: https://docs.astral.sh/uv/

State transitions take a `ViewState` by value and return the next one, so the
event loop is a fold over events rather than a pile of mutations. ratatui does
not own that loop, so it is written out: state and one event in, the next state
out. With several files open the `Workbook` is the only copy of the state, and
the `ViewState` a transition works on is derived from it for the length of one
event and absorbed back afterwards — which is how the cursor comes to belong to
a file while the search belongs to the reader, without any of the transitions
knowing that tabs exist. Insert mode is one more piece of that state — an
`Option` holding the text and the caret — rather than a mode flag with a machine
behind it: a cell is either being typed into or it is not.

`Grid` borrows the `Model` it was measured from, which turns "derive, do not
synchronize" into something the compiler checks: a grid cannot outlive the
commit that replaced the document under it, so it has to be rebuilt rather than
left to drift.

Because the row order is always the file's own, the two tables the grid reads —
the width of every column and the section covering every row — are measured from
the file and never patched to agree with it. An edit does not adjust them
either: it is one more entry in the overlay the grid reads through, and the
widths follow from the file's measurement and that overlay together.

A selection is two corners and a flag, and its totals are a pure function of the
sheet and those corners. They are worked out when the block changes rather than
while the status bar is drawn, because Ctrl-A selects every cell there is and a
frame is drawn thirty times a second.

A document holds its cells one of two ways, behind the same handful of
questions, so nothing above it knows which it is looking at. A text file is
tokenized once: the bytes are left alone and unescaped into a buffer of their
own, so a cell is a slice of the second and knows the range of the first it came
from — no per-cell allocation, and the file's own punctuation still there to be
written back byte for byte. A Parquet sheet is rectangular and has no bytes of
its own, so it is held column by column, one string of concatenated values and
one 32-bit offset per row: four bytes of bookkeeping a cell where the tokenized
form needs twenty, which on a hundred and seventy million cells is the
difference between 3.6 GB and 700 MB — and it only ever holds a window. Only the
visible viewport is ever drawn.

The two buffers are different types, and that is the point. The source is bytes,
because byte-exactness is the promise; the unescaped buffer is a `String`,
repaired as it is built. A report that is not valid UTF-8 therefore shows a
replacement character where the bad byte was and still saves back byte for byte,
because a save copies the source and never the repaired text. Repairing per cell
gives the same answer as repairing the whole file at once, since a quote is
ASCII and can never fall inside a multi-byte sequence.
