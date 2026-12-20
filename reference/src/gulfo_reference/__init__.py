"""An independent reader and checker for Gulfo files (SPEC.md), written from the specification
alone. It reads and validates; it doesn't write. The corpus in ``conformance/`` takes its expected
values from it."""

from .check import Report, check
from .collection import CollectionError, open_collection
from .container import FormatError, Unsupported
from .file import File, GridNotFound, open

__all__ = ["CollectionError", "File", "FormatError", "GridNotFound", "Report", "Unsupported", "check", "open", "open_collection"]
