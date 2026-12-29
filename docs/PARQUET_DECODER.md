# PintailDB's own Parquet decoder

A Parquet scan reads its files with the `parquet` crate's Arrow reader: the crate decodes every page into Arrow
arrays, and the scan then copies those arrays into vectors (`parquet_typed.rs`). The copy, and the arrays freed after
it, took about a sixth of the CPU time of a scan-and-aggregate query on a 108 million row file; the crate's decoding
took a further 0.1 s more than C++'s reader does for the same pages. The native decoder decodes pages straight into
vectors, as C++'s `ColumnReader`s do.

## What it reuses

The crate still reads the footer, the page headers and the compressed pages: `SerializedPageReader` gives each
column chunk's pages decompressed, from the same `PrefetchFile` the Arrow reader reads, so read-ahead and the byte
ranges it fetches stay as they are. Statistics, row group pruning, the page index, the bloom filters and the schema
are the scan's, unchanged. What is new is what turns a page's bytes into values.

## Where it plugs in

`open_file` decides per file, after it has planned the row groups to read. The native reader reads a file when every
column the scan reads of it is one it supports (below) and no page is skipped by the page index; otherwise the file
is read by the Arrow reader as before. The scan's reader is `ScanReader::{Arrow, Native}` and a batch is
`ScanBatch::{Arrow(RecordBatch), Native(NativeBatch)}`: a native batch holds, for each column read, the vector of its
rows, of the type the Arrow path would have made (`read_type`). `batch_chunk` takes such a vector as it is, and does
everything after (casts to the scan's type, byte lengths, virtual columns, filters) the same way for both.

The setting `parquet_native_decoder` (default `true`) turns it off, for comparing the two and as a way around a
problem in it.

## Phase 1 (532): flat columns

- Columns: top-level leaves, not repeated, required or optional (definition level 0 or 1).
- Types: INT32 read as TINYINT, SMALLINT, INTEGER, UTINYINT, USMALLINT, UINTEGER, DATE or DECIMAL; INT64 as BIGINT,
  UBIGINT or DECIMAL; FLOAT; DOUBLE; BOOLEAN; BYTE_ARRAY as VARCHAR with `utf8_validation` strict.
- Encodings: PLAIN, PLAIN_DICTIONARY and RLE_DICTIONARY for values; RLE (and booleans' RLE) for levels; data pages
  of version 1 and 2.
- Strings of a column chunk whose pages are all dictionary-encoded come out as dictionary vectors over the
  dictionary, with a `DictionaryHashes` per dictionary, as `dictionary_vector` makes them; numbers of a dictionary
  are gathered into flat vectors, as C++ does.

## Phase 541: the aggregate in the scan

A GROUP BY over a Parquet scan can be worked out by the scan, one row group at a time, so that the rows of a row
group never leave the decoder. The setting `parquet_aggregate_in_scan` (default `true`) allows it.

- **When** (`planner/scan_groups.rs`; `aggregate_in_scan` in `execution/mod.rs` sets it as the physical plan is made, and
  the distributed planner's cost model counts on it): an aggregate of one grouping
  set, grouped by VARCHAR columns of the scan, of `count(*)`, `count`, `sum` and `avg` of integer or decimal
  columns of the scan stored in at most 64 bits (or such a column cast to a wider integer), with no DISTINCT,
  FILTER or ORDER BY; the first step of a distributed aggregate too, which exports its states. Between the aggregate and
  the scan only projections of columns, and the split of a scan for workers. The scan has no filters, no
  columns it computes, and the native decoder on. The planner gives the scan a `ScanAggregate`: the group columns,
  the columns added up, and the column each aggregate reads.
- **The scan** (`NativeReader`, `Totals`): a row group whose group columns all come out as dictionary vectors is
  added up by the combination of their dictionary indices (a code, at most 65,536 of them), with the NULL of a
  column as one more entry. For each code: the rows, and for each column of values the sum (128 bits) and the values
  that are not NULL. Of at most 16 codes and flat values with no NULLs, the aggregate's own kernels (`count_codes`,
  `direct_sums`) add a batch up. A column of values whose pages are all dictionary-encoded and have no NULLs comes
  out as dictionary indices (`ColumnReader::entry_indices`), and goes into a histogram of code by dictionary entry:
  the sums are the counts times the entries' values, and the values are never gathered. At the end of a row group the
  scan gives one row per code present: the group columns as a dictionary vector of their dictionary, the other
  columns NULL, and a `GroupTotals` attached to every vector of the chunk.
- **Otherwise** the rows are given as before: a row group whose groups are not dictionary-encoded (a dictionary that
  filled up partway), or of too many combinations, or a file the native decoder doesn't read.
- **The aggregate** (`sink_into`): a chunk with `GroupTotals` finds its groups as any chunk does, then
  `AggregateFunction::add_totals` adds each row's totals into its group's state, as `combine_states` puts two
  threads' states together, with the same overflow checks. Such a chunk is never spilled with the rows.

## Filters as the decoder reads (phase 570)

A scan's filter conjuncts on one column each (`ScanFilters::columns`, by column) can run inside `NativeReader`, as
the C++ reader's `PlainSelect` does, so that the rows they drop are never decoded in the other columns.

- **Which** (`native_filters` in `parquet.rs`, as a file or row group is opened): the conjuncts of the first filter
  columns, in their order, as long as each is a column of the file read as it is (no cast, no hive partition, no
  `byte_lengths`). None when the scan reads row numbers (`file_row_number`, the virtual row number or row group
  columns, which count the rows read) or adds up in the scan (`parquet_aggregate_in_scan`).
- **The reader** (`NativeReader::read_filtered`): reads the first filter's column for every row and selects; each
  next filter's column only for the rows kept so far (`ColumnReader::read_rows` with the rows to keep), and then the
  other columns. Plain strings are still read and checked one by one, but only kept rows become strings; numbers are
  read whole and sliced. A filter that fails (a cast, say) is left to the scan, which runs it again over the rows kept
  and raises its error, as before.
- **The scan** (`ScanFilters::apply` with `NativeFiltered`): runs the filters the reader did not, and counts the ones
  it did for the prefetch statistics (`filters_used`, `eliminated`, `had_match`).

Of a 10M-row file, `d > 0.9` with a string column read: 272 ms to 232 ms, where C++ takes 168 ms (snappy, and the
filter's own compare, are most of the rest). A filter that keeps 90% of the rows is as fast as before.

## Snappy pages (phase 571)

The crate's page reader decompresses each page with the `snap` crate, into a buffer it zeroes first. For a Snappy
column chunk the native reader reads the pages itself (`SnappyPages` in `parquet_native.rs`): each header with
`ThriftReader`, the data with `storage::snappy`, a port of the C++ baseline's snappy decoder (the table of tags, the
deferred 64-byte copies of `DecompressBranchless`, pattern extension for short offsets), which writes into a vector's
spare capacity. It is about 20% faster than `snap` and as fast as the C++ decoder: 149 ms for the 386 MB of pages
of a 10M-row file, where `snap` takes 186 ms and the C++ decoder 153 ms.

Anything it does not expect (a header it cannot parse, sizes past the chunk, an encoding the native decoder does
not read, data that does not decompress) hands the chunk to the crate's page reader, skipped to that page, so that
a damaged file reads, or fails, as it did before. Index pages are skipped and page statistics are not read, as the
native decoder never used them. Other codecs still go through the crate.

## Batches read past by their row numbers (phase 572)

Filters that read only the file row number (the conjuncts of the scan's filters, and the active join filters of
the semi join of a Top-N's late materialization) go to the reader as a `RowSkip` (`row_skip` in `parquet.rs`), as
C++'s `RowNumberColumnReader::Filter` checks each vector with `CheckRowIdFilter`. Before each batch the reader
checks the batch's row numbers, as a zone, against them; a batch they rule out is read past (`ColumnReader::skip`)
and given as no rows (`NativeBatch::read_past`), which the scan only counts (`pass_rows`), so the row map keeps the
numbers of the batches after it. A scan whose reader may skip always keeps a row map. A skip at the end of a page
passes over the whole data pages it covers from their headers alone, without reading or decompressing them (only
in the Snappy page reader); the rest of a page is decoded and dropped.

## Later phases

1. TIMESTAMP of milliseconds and nanoseconds and TIME of every unit (TIMESTAMP and TIMESTAMPTZ of microseconds are
   read since phase 706), FIXED_LEN_BYTE_ARRAY decimals and UUIDs, BLOB.
2. DELTA_BINARY_PACKED, DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY, BYTE_STREAM_SPLIT.
3. Page skipping (the page index's row ranges) in the native reader.
4. Strings of plain pages shared with the page buffer rather than copied (`set_strs_shared` with the length
   prefixes stepped over).
5. Lists and structs (repetition levels).
6. Aggregates over dictionary codes in the decoder: done in phase 541 for strings, `count`, `sum` and `avg`;
   `min` and `max`, and groups of integers, are left.
