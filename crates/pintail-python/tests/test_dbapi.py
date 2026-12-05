"""The DB API 2.0 (PEP 249) surface."""

import threading

import pytest

import pintail


def test_module_globals():
    assert pintail.apilevel == "2.0"
    assert pintail.threadsafety == 1
    assert pintail.paramstyle == "qmark"
    assert isinstance(pintail.__version__, str)


def test_exception_hierarchy():
    assert issubclass(pintail.Error, Exception)
    assert issubclass(pintail.Warning, Exception)
    for name in ["InterfaceError", "DatabaseError"]:
        assert issubclass(getattr(pintail, name), pintail.Error)
    for name in ["DataError", "OperationalError", "IntegrityError", "InternalError", "ProgrammingError",
                 "NotSupportedError"]:
        assert issubclass(getattr(pintail, name), pintail.DatabaseError)
    assert issubclass(pintail.CatalogException, pintail.ProgrammingError)
    assert issubclass(pintail.ConstraintException, pintail.IntegrityError)


def test_execute_returns_connection(con):
    assert con.execute("SELECT 1") is con


def test_fetchone_fetchmany_fetchall(con):
    con.execute("SELECT * FROM range(10) t(i)")
    assert con.fetchone() == (0,)
    assert con.fetchmany(3) == [(1,), (2,), (3,)]
    con.arraysize = 2
    assert con.fetchmany() == [(4,), (5,)]
    assert con.fetchall() == [(6,), (7,), (8,), (9,)]
    assert con.fetchone() is None
    assert con.fetchall() == []


def test_fetch_across_batches(con):
    rows = con.execute("SELECT i, i::VARCHAR FROM range(5000) t(i)").fetchall()
    assert len(rows) == 5000
    assert rows[2048] == (2048, "2048")
    assert rows[-1] == (4999, "4999")


def test_fetchmany_across_batches(con):
    con.execute("SELECT i FROM range(3000) t(i)")
    first = con.fetchmany(2047)
    second = con.fetchmany(10)
    assert first[-1] == (2046,)
    assert second == [(i,) for i in range(2047, 2057)]


def test_iteration(con):
    assert [row for row in con.execute("SELECT * FROM range(3)")] == [(0,), (1,), (2,)]


def test_description(con):
    assert con.description is None
    con.execute("SELECT 1 AS a, 'x' AS b")
    assert con.description == [
        ("a", "INTEGER", None, None, None, None, None),
        ("b", "VARCHAR", None, None, None, None, None),
    ]
    assert con.rowcount == -1


def test_fetch_without_result(con):
    with pytest.raises(pintail.ProgrammingError):
        con.fetchall()


def test_multiple_statements(con):
    assert con.execute("CREATE TABLE t (i INT); INSERT INTO t VALUES (1), (2); SELECT sum(i) FROM t").fetchall() == [
        (3,)
    ]


def test_qmark_parameters(con):
    assert con.execute("SELECT ? + ?, ?", [1, 2, "x"]).fetchall() == [(3, "x")]
    assert con.execute("SELECT $1 * 2", (21,)).fetchone() == (42,)


def test_named_parameters(con):
    assert con.execute("SELECT $a || $B", {"a": "x", "b": "y"}).fetchone() == ("xy",)


def test_string_is_not_a_parameter_list(con):
    with pytest.raises(pintail.ProgrammingError):
        con.execute("SELECT ?", "x")


def test_executemany(con):
    con.execute("CREATE TABLE t (i INT, s VARCHAR)")
    con.executemany("INSERT INTO t VALUES (?, ?)", [(1, "a"), (2, "b"), (3, None)])
    assert con.execute("SELECT * FROM t ORDER BY i").fetchall() == [(1, "a"), (2, "b"), (3, None)]


def test_transactions(con):
    con.execute("CREATE TABLE t (i INT)")
    con.begin()
    con.execute("INSERT INTO t VALUES (1)")
    con.rollback()
    assert con.execute("SELECT count(*) FROM t").fetchone() == (0,)
    con.begin()
    con.execute("INSERT INTO t VALUES (1)")
    con.commit()
    assert con.execute("SELECT count(*) FROM t").fetchone() == (1,)
    # no transaction open: commit and rollback do nothing
    con.commit()
    con.rollback()


def test_cursor_shares_database(con):
    con.execute("CREATE TABLE t AS SELECT 7 AS v")
    cur = con.cursor()
    assert cur is not con
    assert cur.execute("SELECT v FROM t").fetchall() == [(7,)]
    # results are per cursor
    con.execute("SELECT 1")
    cur.execute("SELECT 2")
    assert con.fetchall() == [(1,)]
    cur.close()


def test_close(con):
    con.close()
    con.close()
    with pytest.raises(pintail.ProgrammingError):
        con.execute("SELECT 1")
    with pytest.raises(pintail.ProgrammingError):
        con.fetchall()


def test_context_manager():
    with pintail.connect() as con:
        assert con.execute("SELECT 1").fetchone() == (1,)
    with pytest.raises(pintail.ProgrammingError):
        con.execute("SELECT 1")


def test_file_database(tmp_path):
    path = str(tmp_path / "test.db")
    with pintail.connect(path) as con:
        con.execute("CREATE TABLE t AS SELECT 'kept' AS v")
    with pintail.connect(path, read_only=True) as con:
        assert con.execute("SELECT v FROM t").fetchall() == [("kept",)]
        with pytest.raises(pintail.Error):
            con.execute("INSERT INTO t VALUES ('x')")


def test_config(con):
    with pintail.connect(config={"threads": 2, "default_order": "desc"}) as c:
        assert c.description is None
        assert c.execute("SELECT current_setting('threads')").fetchone() == (2,)
        assert c.execute("SELECT * FROM range(3) ORDER BY 1").fetchall() == [(2,), (1,), (0,)]


def test_threads_with_own_cursors(con):
    con.execute("CREATE TABLE t AS SELECT * FROM range(1000) t(i)")
    results = []

    def work():
        cur = con.cursor()
        results.append(cur.execute("SELECT sum(i) FROM t").fetchone()[0])
        cur.close()

    threads = [threading.Thread(target=work) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert results == [499500] * 4
