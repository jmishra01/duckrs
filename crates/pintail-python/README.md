# pintaildb: PintailDB for Python

PintailDB in-process from Python, through a DB API 2.0 (PEP 249) connection. Design and later phases:
`docs/PYTHON_PACKAGE_DESIGN.md`.

```python
import pintail

con = pintail.connect("analytics.db")          # pintail.connect() for a database in memory
con.execute("CREATE TABLE t AS SELECT * FROM range(10) t(i)")
con.execute("SELECT sum(i) FROM t WHERE i > ?", [4]).fetchone()   # (35,)
con.execute("SELECT $name AS greeting", {"name": "hi"}).fetchall()

# results as pyarrow, pandas or Polars, through Arrow
con.execute("SELECT * FROM t").arrow()      # also .df(), .pl(), .fetch_record_batch(n)

# Python dataframes are tables, by their variable name
import polars as pl
scores = pl.DataFrame({"i": [1, 2], "score": [10, 20]})
con.execute("SELECT * FROM t JOIN scores USING (i)").pl()
con.register("scores_view", scores)        # a name that outlives the variable
```

## Develop

From this folder, in a virtual environment:

```bash
pip install maturin pytest
maturin develop            # builds the extension and installs the package, editable
pytest tests
```

`maturin develop --release` for an optimized engine. `maturin build --release` makes a wheel in
`../../target/wheels`; it is an abi3 wheel, one per platform for every CPython from 3.9.
