"""The exceptions PintailDB raises: the PEP 249 classes, and the engine's own errors, which derive from them."""

from __future__ import annotations


class Warning(Exception):  # noqa: A001 - the name PEP 249 gives it
    pass


class Error(Exception):
    pass


class InterfaceError(Error):
    pass


class DatabaseError(Error):
    pass


class DataError(DatabaseError):
    pass


class OperationalError(DatabaseError):
    pass


class IntegrityError(DatabaseError):
    pass


class InternalError(DatabaseError):
    pass


class ProgrammingError(DatabaseError):
    pass


class NotSupportedError(DatabaseError):
    pass


# the engine's errors, by the kind of error the engine reports
class CatalogException(ProgrammingError):
    pass


class BinderException(ProgrammingError):
    pass


class ParserException(ProgrammingError):
    pass


class InvalidInputException(ProgrammingError):
    pass


class PermissionException(ProgrammingError):
    pass


class DependencyException(ProgrammingError):
    pass


class ConstraintException(IntegrityError):
    pass


class ConversionException(DataError):
    pass


class OutOfRangeException(DataError):
    pass


class DivideByZeroException(DataError):
    pass


class SequenceException(DataError):
    pass


class TransactionException(OperationalError):
    pass


class IOException(OperationalError):
    pass


class ConnectionException(OperationalError, ProgrammingError):
    """A connection that was closed. An OperationalError as in the C++ baseline's package, and a ProgrammingError as
    PEP 249 (and pintaildb before it had this class) gives a closed connection."""


class InterruptException(OperationalError):
    pass


class OutOfMemoryException(OperationalError):
    pass


class SerializationException(OperationalError):
    pass


class NotImplementedException(NotSupportedError):
    pass


class InternalException(InternalError):
    pass


__all__ = [
    "Warning",
    "Error",
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "CatalogException",
    "BinderException",
    "ParserException",
    "InvalidInputException",
    "PermissionException",
    "DependencyException",
    "ConstraintException",
    "ConversionException",
    "OutOfRangeException",
    "DivideByZeroException",
    "SequenceException",
    "TransactionException",
    "IOException",
    "ConnectionException",
    "InterruptException",
    "OutOfMemoryException",
    "SerializationException",
    "NotImplementedException",
    "InternalException",
]
