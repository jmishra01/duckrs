"""PintailDB: an in-process analytical SQL database.

    import pintail

    con = pintail.connect("analytics.db")      # pintail.connect() for a database in memory
    con.execute("SELECT 42 AS answer").fetchall()

The connection follows the Python DB API 2.0 (PEP 249) and is its own cursor.
"""

from __future__ import annotations

from importlib.metadata import PackageNotFoundError, version as _version

from pintail._pintail import Connection, connect
from pintail.exceptions import *  # noqa: F403
from pintail.exceptions import __all__ as _exceptions

try:
    __version__ = _version("pintaildb")
except PackageNotFoundError:  # running from a source tree without installing
    __version__ = "0+unknown"

# PEP 249 module globals
apilevel = "2.0"
threadsafety = 1  # threads may share the module, not connections: use cursor() for a connection per thread
paramstyle = "qmark"  # `?`; `$1` and `$name` (with a dict) work too

__all__ = ["Connection", "connect", "apilevel", "threadsafety", "paramstyle", "__version__", *_exceptions]
