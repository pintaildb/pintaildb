"""The Python half of the scan of pandas frames (src/scan.rs): their schema, and a stream of some of their columns,
converted to Arrow a batch at a time so the frame is never in memory twice."""

from __future__ import annotations

from typing import Any, Optional, Sequence

# rows per batch: enough that the per-batch cost of the conversion doesn't show, few enough to stay small
BATCH_ROWS = 122_880


def pandas_schema(frame: Any) -> Any:
    """The Arrow schema of `frame`'s columns (its index is not a column, as in `Table.from_pandas(preserve_index=False)`)."""
    import pyarrow as pa  # type: ignore[import-untyped,import-not-found,unused-ignore]  # pyarrow has no types

    return pa.Schema.from_pandas(frame, preserve_index=False).remove_metadata()


def pandas_reader(frame: Any, columns: Optional[Sequence[int]]) -> Any:
    """A `pyarrow.RecordBatchReader` of the columns `columns` (by position; all when `None`) of `frame`."""
    import pyarrow as pa  # type: ignore[import-untyped,import-not-found,unused-ignore]  # pyarrow has no types

    schema = pandas_schema(frame)
    if columns is not None:
        frame = frame.iloc[:, list(columns)]
        schema = pa.schema([schema.field(i) for i in columns])

    def batches() -> Any:
        for start in range(0, len(frame), BATCH_ROWS):
            part = frame.iloc[start : start + BATCH_ROWS]
            yield pa.RecordBatch.from_pandas(part, schema=schema, preserve_index=False)

    return pa.RecordBatchReader.from_batches(schema, batches())
