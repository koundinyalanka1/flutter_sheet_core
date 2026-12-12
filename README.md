# flutter_sheet_core

DocHelper's spreadsheet engine (Excel, OpenDocument and CSV), written from
scratch in Rust, with a Dart API over `dart:ffi`.

The evaluator handles `LET`, `SEQUENCE`, `FILTER`, `SORT`, `SORTBY`,
`UNIQUE`, `TAKE`, `DROP`, `CHOOSECOLS`, `CHOOSEROWS`, `TOCOL`, `TOROW`,
`HSTACK` and `VSTACK`. Direct array results can grow or shrink up to
100,000 cells within the workbook budget. Existing data blocks the spill.
Edit the anchor cell to resize a result. Use `A1#` to reference a spill
and `@` for implicit intersection. Inline `LAMBDA` works with `MAP`,
`REDUCE`, `SCAN`, `BYROW`, `BYCOL` and `MAKEARRAY`. Workbook and sheet
names can define a `LAMBDA` for direct calls or use in these helpers.
Set `defineName` with a name, an optional sheet index and a `refersTo`
formula. Local definitions take precedence. Every cell evaluation allows
up to 16 nested name evaluations and 8,192 total name evaluations within
the expression and array limits. Save writes XLSX array formula ranges.
Excel may treat these as fixed ranges.

`SheetLayout.charts` supplies previews for worksheet drawings and chart
sheets. Local single-row or single-column ranges use current values.
Other sources keep the saved cache. Refresh the layout after editing
source cells. Column, line and area combinations can use two value
axes. Use `formatChart` to change plain titles, literal series names and simple series colours.
Undo restores the prior XML. The engine leaves references and caches
intact and copies unedited chart parts unchanged.

`rust/crates/sheet_core`:

| Module | What it does |
| --- | --- |
| `refs`, `value`, `datetime` | A1 references; Excel's coercion, comparison and 15-digit rules; 1900/1904 date serials |
| `numfmt` | The full Excel number-format language, including Indian lakh/crore grouping |
| `input` | What typed text means (formulas, numbers, percentages, currency, dates and times in the locale's order) |
| `formula` | Parser, printer (Excel, OOXML `_xlfn.` and OpenFormula forms), reference adjustment, the evaluator, and about 280 worksheet functions |
| `model`, `style` | Workbooks, sheets of sparse cells, styles that are only ever appended |
| `calc` | Dependency-driven recalculation: only what an edit affects, plus volatile formulas; circular references kept and reported |
| `edit` | Every edit as an `Op` (typing, formatting, rows and columns, sheets, fill, paste, sort, replace, names) with undo and redo |
| `xlsx` | XLSX/XLSM read and in-place write: unchanged parts copied byte for byte, only changed sheets regenerated, styles and shared strings appended, `calcChain.xml` dropped |
| `ods` | ODS read and in-place write: unchanged tables kept verbatim, OpenFormula translated both ways, comments, validations and conditional formats kept |
| `xls` | Excel 97-2003 and WPS Spreadsheets (BIFF8 in an OLE2 file) read: values, shared strings, formulas decompiled to text (shared and array formulas, 3-D references, names), number formats, fonts, fills, borders, merges, sizes and frozen panes; saved as XLSX |
| `vintage` | Keeps supported local formulas, number formats, custom sizes and date systems from Excel 2–4 worksheets and 5/95 workbooks. Reads stored values from WKS/WK1, DBF, SYLK and DIF. Skips deleted DBF records and leaves memo files alone. |
| `doc_iwork` through `vintage/packaged` | Imports Apple Numbers XML and IWA workbooks as XLSX. Each table becomes a worksheet. Table names are shortened and disambiguated to fit Excel. Stored values include cached formula results. Text columns widen to fit labels up to a limit of 52 character widths. Wider tables may print across more pages. Dates, timestamps and durations stay numeric with standard XLSX formats and wider columns. Dates outside 1900–9999 and negative or very long durations use day counts with a warning. Original styling, charts and formula definitions are omitted. |
| `vintage/packaged` | Imports binary Excel (XLSB) and OpenOffice Calc (SXC). Calc keeps simple local expressions, shifts relative references in repeated cells and recognizes dates, durations and percentages. Uses local package relationships only. XLSB retains supported local BIFF12 formulas, number formats and row and column sizes. Unsupported formulas use their last stored results. The new XLSX omits macros and charts. Unformatted dates may appear as numbers. |
| `csv` | CSV/TSV with encoding, delimiter and `sep=` detection; each field's text kept until edited |
| `pdf` | Printing to PDF: pages down then across, fit-to-width for slightly wide sheets, fills, borders, alignment, wrapping, merged cells, overflowing text |

A flat OpenDocument spreadsheet (`.fods`, one XML file, told by its
content) is turned into the package it stands for by `doc_odf` and read as
ODS. Like an `.xls`, it is not written back: `WorkbookInfo.importedFrom`
names it (`fods`, `xls`), `writesBack` is false, and `saveFormat` (ODS)
is what to save it as, in a new file.

`rust/crates/sheet_ffi` exports the engine to Dart (`sheet_open`,
`sheet_cells_json`, `sheet_apply`, `sheet_save`, ...). `lib/` holds the Dart
API: `SheetCore.open/create` return a `SheetBook`.

```bash
(cd rust && cargo test)
cargo run --release --example sheetcli -- dump book.xlsx   # from rust/
```
