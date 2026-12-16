"""Selectors: sets of columns picked by name or type when a frame runs, as in `polars.selectors`.

    import pintaildb.selectors as cs

    frame.select(cs.numeric())                 # the numeric columns
    frame.select(cs.numeric().sum())           # each one summed, named after its column
    frame.with_columns(cs.string().str.to_uppercase())
    frame.select(cs.all() - cs.by_name("id"))  # selectors combine with |, &, - and ~

A selector stands where columns are listed: `select`, `with_columns` and `GroupBy.agg`.
"""

from __future__ import annotations

from pintaildb._pintaildb import Selector as Selector, _selector


def _names(args: tuple[object, ...]) -> list[str]:
    out: list[str] = []
    for arg in args:
        if isinstance(arg, (list, tuple)):
            out.extend(str(a) for a in arg)
        else:
            out.append(str(arg))
    return out


def all() -> Selector:  # noqa: A001
    """Every column."""
    return _selector("all")


def by_name(*names: str | list[str]) -> Selector:
    """These columns, in the frame's order."""
    return _selector("by_name", _names(names))


def matches(pattern: str) -> Selector:
    """The columns whose names the regular expression matches somewhere."""
    return _selector("matches", [pattern])


def starts_with(*prefixes: str) -> Selector:
    """The columns whose names start with one of these."""
    return _selector("starts_with", _names(prefixes))


def ends_with(*suffixes: str) -> Selector:
    """The columns whose names end with one of these."""
    return _selector("ends_with", _names(suffixes))


def contains(*substrings: str) -> Selector:
    """The columns whose names hold one of these."""
    return _selector("contains", _names(substrings))


def numeric() -> Selector:
    """Integer, floating-point and decimal columns."""
    return _selector("numeric")


def integer() -> Selector:
    """Integer columns."""
    return _selector("integer")


def float() -> Selector:  # noqa: A001
    """FLOAT and DOUBLE columns."""
    return _selector("float")


def string() -> Selector:
    """VARCHAR columns."""
    return _selector("string")


def temporal() -> Selector:
    """Date, time, timestamp and interval columns."""
    return _selector("temporal")


def boolean() -> Selector:
    """BOOLEAN columns."""
    return _selector("boolean")


__all__ = [
    "Selector",
    "all",
    "boolean",
    "by_name",
    "contains",
    "ends_with",
    "float",
    "integer",
    "matches",
    "numeric",
    "starts_with",
    "string",
    "temporal",
]
