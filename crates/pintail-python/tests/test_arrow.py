"""Arrow out (pyarrow, pandas, Polars, the PyCapsule stream) and Python dataframes in, by name."""

import datetime
import decimal

import pytest

import pintail

pa = pytest.importorskip("pyarrow")


# --- results out ---


def test_arrow_table(con):
    table = con.execute("SELECT i, i::VARCHAR AS s FROM range(5) t(i)").arrow()
    assert isinstance(table, pa.Table)
    assert table.schema.names == ["i", "s"]
    assert table.schema.field("i").type == pa.int64()
    assert table.column("s").to_pylist() == ["0", "1", "2", "3", "4"]
    assert con.execute("SELECT 1").fetch_arrow_table().num_rows == 1


def test_arrow_types(con):
    table = con.execute(
        "SELECT 1.5::DECIMAL(4,2) AS d, DATE '2020-01-02' AS dt, TIMESTAMP '2020-01-02 03:04:05' AS ts, "
        "[1, 2] AS l, {'a': 1} AS st, NULL::INTEGER AS n"
    ).arrow()
    assert table.schema.field("d").type == pa.decimal128(4, 2)
    assert table.to_pylist() == [
        {
            "d": decimal.Decimal("1.50"),
            "dt": datetime.date(2020, 1, 2),
            "ts": datetime.datetime(2020, 1, 2, 3, 4, 5),
            "l": [1, 2],
            "st": {"a": 1},
            "n": None,
        }
    ]


def test_empty_result_keeps_schema(con):
    table = con.execute("SELECT 1 AS a, 'x' AS b WHERE false").arrow()
    assert table.num_rows == 0
    assert table.schema.names == ["a", "b"]


def test_arrow_takes_the_rest(con):
    con.execute("SELECT * FROM range(10) t(i)")
    assert con.fetchmany(3) == [(0,), (1,), (2,)]
    assert con.arrow().column("i").to_pylist() == list(range(3, 10))
    assert con.fetchall() == []


def test_large_result_in_few_batches(con):
    table = con.execute("SELECT i FROM range(100000) t(i)").arrow()
    assert table.num_rows == 100000
    assert len(table.column("i").chunks) == 1


def test_fetch_record_batch(con):
    reader = con.execute("SELECT i FROM range(5000) t(i)").fetch_record_batch(2000)
    assert isinstance(reader, pa.RecordBatchReader)
    sizes = [batch.num_rows for batch in reader]
    assert sizes == [2000, 2000, 1000]


def test_no_result(con):
    with pytest.raises(pintail.ProgrammingError):
        con.arrow()


def test_pandas(con):
    pd = pytest.importorskip("pandas")
    frame = con.execute("SELECT i, i * 1.5 AS f, 'x' || i AS s FROM range(3) t(i)").df()
    assert isinstance(frame, pd.DataFrame)
    assert list(frame.columns) == ["i", "f", "s"]
    assert frame["f"].tolist() == [0.0, 1.5, 3.0]
    assert con.execute("SELECT 1 AS a").fetchdf()["a"].tolist() == [1]


def test_polars(con):
    pl = pytest.importorskip("polars")
    frame = con.execute("SELECT i, 'x' || i AS s FROM range(3) t(i)").pl()
    assert isinstance(frame, pl.DataFrame)
    assert frame.to_dict(as_series=False) == {"i": [0, 1, 2], "s": ["x0", "x1", "x2"]}


def test_capsule_stream(con):
    pl = pytest.importorskip("polars")
    frame = pl.DataFrame(con.execute("SELECT 42 AS a"))
    assert frame.to_dict(as_series=False) == {"a": [42]}
    table = pa.table(con.execute("SELECT 'x' AS s"))
    assert table.to_pylist() == [{"s": "x"}]


def test_tpch_query_to_polars(con):
    pl = pytest.importorskip("polars")
    con.execute("CALL dbgen(sf=0.01)")
    frame = con.execute(
        """
        SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qty, count(*) AS count_order
        FROM lineitem
        WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL 90 DAY
        GROUP BY l_returnflag, l_linestatus
        ORDER BY l_returnflag, l_linestatus
        """
    ).pl()
    assert frame.height == 4
    assert frame["count_order"].sum() == con.execute(
        "SELECT count(*) FROM lineitem WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL 90 DAY"
    ).fetchone()[0]


# --- dataframes in ---


def test_scan_pyarrow_table(con):
    arrow_table = pa.table({"k": [1, 2, 3], "v": ["a", "b", "c"]})
    assert con.execute("SELECT v FROM arrow_table WHERE k >= 2 ORDER BY k").fetchall() == [("b",), ("c",)]


def test_scan_pyarrow_batch_and_reader(con):
    batch = pa.record_batch({"k": [1, 2]})
    assert con.execute("SELECT sum(k) FROM batch").fetchone() == (3,)
    reader = pa.RecordBatchReader.from_batches(batch.schema, [batch, batch])
    assert con.execute("SELECT count(*) FROM reader").fetchone() == (4,)


def test_scan_pandas(con):
    pd = pytest.importorskip("pandas")
    frame = pd.DataFrame({"x": [1.0, 2.5], "s": ["a", None]})
    assert con.execute("SELECT sum(x), count(s) FROM frame").fetchone() == (3.5, 1)


def test_scan_polars(con):
    pl = pytest.importorskip("polars")
    frame = pl.DataFrame({"id": [1, 2, 3], "name": ["a", "b", "c"]})
    lazy = frame.lazy().filter(pl.col("id") > 1)
    assert con.execute("SELECT name FROM frame WHERE id = 2").fetchall() == [("b",)]
    assert con.execute("SELECT count(*) FROM lazy").fetchone() == (2,)


def test_scan_nested_types(con):
    nested = pa.table(
        {
            "l": pa.array([[1, 2], None, []], pa.list_(pa.int32())),
            "s": pa.array([{"a": 1, "b": "x"}, {"a": 2, "b": None}, None]),
        }
    )
    rows = con.execute("SELECT l, s FROM nested").fetchall()
    assert rows == [([1, 2], {"a": 1, "b": "x"}), (None, {"a": 2, "b": None}), ([], None)]


def test_scan_round_trip(con):
    original = con.execute(
        "SELECT i, i::VARCHAR AS s, DATE '2020-01-01' + i::INTEGER AS d FROM range(3000) t(i)"
    ).arrow()
    back = con.execute("SELECT * FROM original").arrow()
    assert back.equals(original)


def test_scan_join_with_table(con):
    con.execute("CREATE TABLE people AS SELECT * FROM (VALUES (1, 'ann'), (2, 'bob')) t(id, name)")
    scores = pa.table({"id": [1, 2, 2], "score": [10, 20, 30]})
    assert con.execute(
        "SELECT name, sum(score) FROM people JOIN scores USING (id) GROUP BY name ORDER BY name"
    ).fetchall() == [("ann", 10), ("bob", 50)]


def test_scan_global():
    with pintail.connect() as con:
        assert con.execute("SELECT * FROM GLOBAL_TABLE").fetchall() == [(7,)]


GLOBAL_TABLE = pa.table({"g": [7]})


def test_local_shadows_global(con):
    GLOBAL_TABLE = pa.table({"g": [8]})  # noqa: N806
    assert con.execute("SELECT * FROM GLOBAL_TABLE").fetchall() == [(8,)]
    del GLOBAL_TABLE


def test_catalog_table_wins(con):
    con.execute("CREATE TABLE shadowed AS SELECT 'table' AS v")
    shadowed = pa.table({"v": ["dataframe"]})
    assert con.execute("SELECT v FROM shadowed").fetchall() == [("table",)]
    del shadowed


def test_other_objects_are_not_tables(con):
    not_a_table = [1, 2, 3]
    with pytest.raises(pintail.CatalogException):
        con.execute("SELECT * FROM not_a_table")
    del not_a_table


def test_register(con):
    con.register("Registered", pa.table({"a": [1, 2]}))
    assert con.execute("SELECT sum(a) FROM registered").fetchone() == (3,)
    assert con.execute("SELECT sum(a) FROM REGISTERED").fetchone() == (3,)
    con.unregister("registered")
    with pytest.raises(pintail.CatalogException):
        con.execute("SELECT * FROM registered")


def test_registered_per_connection(con):
    con.register("mine", pa.table({"a": [1]}))
    other = con.cursor()
    with pytest.raises(pintail.CatalogException):
        other.execute("SELECT * FROM mine")
    other.close()


def test_unreadable_type(con):
    bad = pa.table({"d": pa.array([1], pa.decimal256(60, 0))})
    with pytest.raises(pintail.Error):
        con.execute("SELECT * FROM bad")
    del bad
