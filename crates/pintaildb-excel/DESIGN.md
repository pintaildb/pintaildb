# pintaildb-excel: design

For people working on the crate. To use it, see [`README.md`](README.md).

Reads and writes Excel workbooks (`.xlsx`) from SQL. It adds the table function `read_xlsx` (options `header`,
`sheet`, `range`, `all_varchar`, `ignore_errors`, `stop_at_empty`, `empty_as_varchar`, `normalize_names`), the copy
format `xlsx` (`COPY ... TO 'f.xlsx' (FORMAT xlsx)` with `HEADER`, `SHEET`, `SHEET_ROW_LIMIT` and `MODE 'create'`,
`'append'` or `'replace'`, and `COPY t FROM 'f.xlsx'`), a replacement scan so `SELECT * FROM 'f.xlsx'` works, and
the scalar functions `text(DOUBLE, VARCHAR)` and its alias `excel_text`, which format a number with an Excel number
format. It reads and writes the zip container itself and pulls the XML through `quick-xml`. Files are opened through
the host's file system, so remote paths work as local ones do. It is written as an extension on the SDK
(`pintaildb-extension`), which gives it casts, files and the keyword list from the host, and is used two ways:
`pintaildb-database` links it in and registers it on every new database through the extension ABI when its `excel` feature
is on, and `extensions/excel` builds it as `excel.pintaildb_extension`, which `LOAD` takes.

## How it works

An `.xlsx` file is a zip archive of XML parts, and every cell in it is text. Reading and writing are conversions
between that text and typed vectors:

```
read_xlsx                                            COPY ... TO (FORMAT xlsx)
  zip entry, inflated as it is read                    each column cast to text as a whole vector:
    → workbook.xml, rels, styles, shared strings         dates/times → Excel serial numbers
    → sheet XML pulled one event at a time               BOOLEAN → 1 / 0, the rest → VARCHAR
    → cells into VARCHAR vectors, 2048 rows             → <c> elements, styled for dates and times
    → each column cast to its type in one call          → sheet XML deflated into a new zip entry
      (number cells with a date style: serial → DATE/TIMESTAMP)
```

## Design

**Bind reads only as much as it needs.** The sheet is streamed, never loaded whole. Without a `range`, bind reads
the sheet up to its first row with data to find where the table starts and how wide it is (`sniff_range`), then
reads it again up to the first data row to decide the header and the column types (`sniff_header`). A column's type
comes from its first data cell: a string cell is VARCHAR, a boolean cell (or the text `true` / `false`) BOOLEAN, and
a number cell DOUBLE, or DATE, TIME or TIMESTAMP when its style's number format is a date or time format
(`parsers::cell_styles`). Shared strings are only looked up for the header at bind (`search_shared_strings`). The
scan then streams the sheet once more.

**Cells are cast a vector at a time.** The scan writes the text of each cell into a VARCHAR vector (shared strings
are looked up in the `StringTable`), and at the end of each chunk casts each column to its type with one vector
cast, which the host does (`cast_vector`). A cell that does not cast is an error naming the cell, or NULL with `ignore_errors`. Writing goes the same
way in reverse: `column_text` turns each column into text with one cast per chunk before the rows are written out.

**The XML is pulled, not pushed.** `xml.rs` wraps `quick-xml` as a pull reader, so a reader that has what it needs
just stops pulling; the range and header sniffers end early this way. `zip.rs` reads the central directory (with
ZIP64) and inflates an entry as it is read; `zip_write.rs` deflates each entry as it is written, with a data
descriptor after it.

**Appending rebuilds the archive.** `MODE 'append'` (a new sheet) and `'replace'` (a sheet of the same name
rewritten) copy every other entry of the old archive as it is stored, write the new sheet, and patch the workbook,
relationships, content types and styles so the new sheet's date and time styles exist (`append.rs`).

**The number formatter is self-contained.** `numformat/` scans a format code into sections and symbols
(`zforscan.rs`) and formats a number with it (`zformat.rs`), with its own calendar arithmetic and en-US locale data.
It works on strings of `char`, one per byte of the format string. Its files carry an Apache License 2.0 header,
which stays when they are edited.

## Where to add things

| To add | Start in |
|---|---|
| a `read_xlsx` option | `read_xlsx_function` in `src/lib.rs` and `parse_options` in `src/read.rs` |
| a COPY TO option | `parse_copy_to_options` in `src/copy.rs` |
| a cell type or date style | `CellType` and `Cell::column_type` in `src/parts.rs`, styles in `src/parsers.rs` |
| a number format feature | `src/numformat/zforscan.rs` (scanning) and `src/numformat/zformat.rs` (output), with a case in `src/numformat/tests.rs` |

## Files

Every source file, with what it holds.

| File | What it does |
|---|---|
| `src/lib.rs` | `init`, `entry`, `read_xlsx_function`: what the extension registers (`read_xlsx`, the copy format, `text`, the `.xlsx` replacement scan) and its entry point for linking it in |
| `src/read.rs` | `ReadXlsx`: the bind of `read_xlsx` (options, sheet lookup, header and type sniffing, COPY FROM column check) and its scan; serial numbers to dates and times |
| `src/sheet.rs` | `SheetEvents`, `sniff_range`, `sniff_header`: streams the rows and cells of a sheet and detects its range and header |
| `src/parsers.rs` | `workbook_sheets`, `relations`, `cell_styles`, `StringTable`: reads the workbook's sheets, relationships, styles and shared strings |
| `src/parts.rs` | `CellPos`, `CellRange`, `CellType`, `Cell`: cell addresses, ranges and cell kinds, and the column type a cell gives |
| `src/copy.rs` | `WriteXlsx`: the COPY TO function; writes a sheet of inline strings, numbers and styled dates and times, plus the workbook parts |
| `src/append.rs` | `Appender`: `MODE 'append'` and `'replace'`, which rebuild the archive and patch the workbook, relationships, content types and styles |
| `src/zip.rs` | `ZipArchive`, `EntryReader`: reads the central directory (with ZIP64) and stored or deflated entries |
| `src/zip_write.rs` | `ZipWriter`: writes deflated entries with data descriptors, then the central directory (ZIP64 where needed) |
| `src/xml.rs` | `XmlReader`, `match_tag`, `attribute`: a pull reader over `quick-xml` with tag and attribute helpers |
| `src/text.rs` | `functions`: the scalar functions `text(DOUBLE, VARCHAR)` and `excel_text` |
| `src/numformat/mod.rs` | `format_number`, `try_format_number`: the number formatter's entry points |
| `src/numformat/zforscan.rs` | `ImpSvNumberformatScan`: scans a format code into its sections and symbols |
| `src/numformat/zformat.rs` | `SvNumberformat`: formats a number with a scanned format code (`get_output_string`) |
| `src/numformat/scan.rs` | `ImpSvNumberInputScan`: reads numbers in condition values such as `[>100]` |
| `src/numformat/rtl_math.rs` | `double_to_ustring`, `math_round`: number-to-text conversion and rounding |
| `src/numformat/calendar.rs` | `Calendar`, `Date`, `Time`, `DateTime`: the calendar arithmetic behind date and time formats |
| `src/numformat/locale.rs` | `LocaleData`: en-US month, day, era and keyword names |
| `src/numformat/tests.rs` | unit tests of the formatter over many format codes, including inputs that must not panic |
