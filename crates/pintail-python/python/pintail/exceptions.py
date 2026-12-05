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


__all__ = [name for name, value in list(globals().items()) if isinstance(value, type) and issubclass(value, Exception)]
