"""Tests for sql_runner.py. Run with: uv run pytest (from runtime/), or dev/test.sh."""

import datetime
import decimal
import json
import math
import pathlib
import sys

import duckdb
import polars as pl
import pyarrow.parquet as pq
import pytest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))
import sql_runner  # noqa: E402


@pytest.fixture
def dirs(tmp_path, monkeypatch):
    inp, work = tmp_path / "input", tmp_path / "work"
    inp.mkdir()
    work.mkdir()
    monkeypatch.setattr(sql_runner, "INPUT_DIR", inp)
    monkeypatch.setattr(sql_runner, "WORK_DIR", work)
    return inp, work


def run(dirs, query, names, monkeypatch):
    inp, work = dirs
    (work / "q.sql").write_text(query)
    monkeypatch.setattr(sys, "argv", ["sql_runner.py", str(work / "q.sql"), *names])
    # The runner locks DuckDB to /input; point that at the test's input dir.
    real_connect = duckdb.connect

    def connect(*a, **kw):
        con = real_connect(*a, **kw)
        orig = con.execute

        class Con:
            def __getattr__(self, n):
                return getattr(con, n)

            def execute(self, sql, *args):
                return orig(sql.replace("['/input/']", f"['{inp}/']"), *args)

        return Con()

    monkeypatch.setattr(sql_runner.duckdb, "connect", connect)
    code = sql_runner.main()
    result = json.loads((work / "result.json").read_text()) if (work / "result.json").exists() else None
    return code, result


def test_data_is_the_first_input_not_the_alphabetically_first(dirs, monkeypatch):
    inp, _ = dirs
    pl.DataFrame({"x": range(3)}).write_parquet(inp / "sales.parquet")
    pl.DataFrame({"x": range(7)}).write_parquet(inp / "customers.parquet")
    code, r = run(dirs, "select count(*) as n from data", ["sales.parquet", "customers.parquet"], monkeypatch)
    assert code == 0
    assert r["rows"] == [{"n": 3}], "`data` must be sales (first input), not customers (alphabetically first)"
    code, r = run(dirs, "select (select count(*) from sales) s, (select count(*) from customers) c", ["sales.parquet", "customers.parquet"], monkeypatch)
    assert r["rows"] == [{"s": 3, "c": 7}]


@pytest.mark.parametrize(
    "names, error",
    [
        (["a-b.parquet", "a_b.parquet"], "both be the view `a_b`"),
        (["Sales.parquet", "sales.parquet"], "both be the view"),  # case-insensitive
        (["x.parquet", "data.parquet"], "reserved for the first input"),
        (["x.parquet", "DATA.parquet"], "reserved for the first input"),
    ],
)
def test_ambiguous_view_names_are_rejected(names, error):
    with pytest.raises(sql_runner.InputError, match=error):
        sql_runner.plan_views(names)


def test_view_names():
    assert sql_runner.plan_views(["data.parquet", "b.parquet"]) == [("data", "data.parquet"), ("b", "b.parquet")]
    assert sql_runner.view_name("2024-sales.parquet") == "t_2024_sales"
    assert sql_runner.view_name(".parquet") == "input"


def test_ambiguous_inputs_fail_the_job(dirs, monkeypatch, capsys):
    inp, _ = dirs
    for n in ["a-b.parquet", "a_b.parquet"]:
        pl.DataFrame({"x": [1]}).write_parquet(inp / n)
    code, r = run(dirs, "select 1", ["a-b.parquet", "a_b.parquet"], monkeypatch)
    assert code == 2 and r is None
    assert "both be the view" in capsys.readouterr().err


def test_values_are_exact():
    assert sql_runner.jsonable(decimal.Decimal("12345678901234567890.1234567890")) == "12345678901234567890.1234567890"
    assert sql_runner.jsonable(decimal.Decimal("1.50")) == "1.50"
    assert sql_runner.jsonable(decimal.Decimal("12500.00")) == 12500
    assert sql_runner.jsonable(170141183460469231731687303715884105727) == 170141183460469231731687303715884105727
    assert sql_runner.jsonable(math.nan) == "NaN"
    assert sql_runner.jsonable(-math.inf) == "-Infinity"
    assert sql_runner.jsonable(datetime.date(2026, 12, 13)) == "2026-12-13"
    assert sql_runner.jsonable(b"\x01\xff") == "01ff"
    assert sql_runner.jsonable({"a": [decimal.Decimal("0.1")]}) == {"a": ["0.1"]}


def test_high_precision_and_special_values_end_to_end(dirs, monkeypatch):
    q = """select 1234567890123456.1234567890::DECIMAL(38,10) as money,
                  sum(x)::HUGEINT as total, 'nan'::DOUBLE as f, DATE '2026-12-13' as d
           from (select 1 as x)"""
    code, r = run(dirs, q, [], monkeypatch)
    assert code == 0
    assert r["rows"] == [{"money": "1234567890123456.1234567890", "total": 1, "f": "NaN", "d": "2026-12-13"}]
    assert r["types"][0] == "decimal128(38, 10)"


def test_empty_result(dirs, monkeypatch):
    code, r = run(dirs, "select 1 as a where false", [], monkeypatch)
    assert code == 0
    assert r == {"columns": ["a"], "types": ["int32"], "row_count": 0, "rows": [], "rows_truncated": False}
    assert pq.read_table(dirs[1] / "result.parquet").num_rows == 0


def test_large_result_is_streamed_and_preview_bounded(dirs, monkeypatch):
    code, r = run(dirs, "select range as i, repeat('x', 10) as s from range(300000)", [], monkeypatch)
    assert code == 0
    assert r["row_count"] == 300000
    assert len(r["rows"]) == sql_runner.PREVIEW_ROWS and r["rows_truncated"] is True
    assert pq.read_table(dirs[1] / "result.parquet").num_rows == 300000


def test_wide_rows_are_bounded_by_bytes(dirs, monkeypatch):
    code, r = run(dirs, "select range as i, repeat('y', 5000) as big from range(500)", [], monkeypatch)
    assert code == 0
    assert r["row_count"] == 500 and r["rows_truncated"] is True
    assert 0 < len(r["rows"]) < 500
    assert len((dirs[1] / "result.json").read_bytes()) <= 1 << 20, "must stay under the API's 1 MiB result limit"


def test_statement_without_result(dirs, monkeypatch):
    code, r = run(dirs, "create table t(a int)", [], monkeypatch)
    assert code == 0 and r["row_count"] == 0 and r["rows"] == []
