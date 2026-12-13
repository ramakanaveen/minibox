"""Runs a DuckDB SQL job inside the sandbox.

Every file in /input is exposed as a view named after the file (without
extension), plus `data` for the first input. The query result is written to
/work/result.parquet, and its first PREVIEW_ROWS rows to /work/result.json.

Usage: python -I -B sql_runner.py /job/query.sql
"""

import datetime
import decimal
import json
import pathlib
import re
import sys

import duckdb
import pyarrow.parquet as pq

PREVIEW_ROWS = 1000
INPUT_DIR = pathlib.Path("/input")
WORK_DIR = pathlib.Path("/work")


def to_json(o):
    """JSON for values the json module doesn't know (DuckDB sums are DECIMAL/HUGEINT)."""
    if isinstance(o, decimal.Decimal):
        return int(o) if o == o.to_integral_value() else float(o)
    if isinstance(o, (datetime.date, datetime.datetime, datetime.time)):
        return o.isoformat()
    if isinstance(o, bytes):
        return o.hex()
    return str(o)


def view_name(path: pathlib.Path) -> str:
    name = re.sub(r"[^A-Za-z0-9_]", "_", path.name.split(".")[0]) or "input"
    return name if not name[0].isdigit() else f"t_{name}"


def source_sql(path: pathlib.Path) -> str:
    target = f"{path}/**/*.parquet" if path.is_dir() else str(path)
    return "read_parquet('" + target.replace("'", "''") + "')"


def main() -> int:
    query = pathlib.Path(sys.argv[1]).read_text()
    con = duckdb.connect(":memory:", config={"enable_external_access": True})
    inputs = sorted(INPUT_DIR.iterdir()) if INPUT_DIR.exists() else []
    names = [view_name(p) for p in inputs]
    for name, path in zip(names, inputs):
        con.execute(f'CREATE VIEW "{name}" AS SELECT * FROM {source_sql(path)}')
    if inputs and "data" not in names:
        con.execute(f"CREATE VIEW data AS SELECT * FROM {source_sql(inputs[0])}")
    # Lock DuckDB down before running user SQL: files only under /input, no
    # extensions or network. (The sandbox enforces this too; this is a second layer.)
    con.execute("SET allowed_directories = ['/input/']")
    con.execute("SET enable_external_access = false")
    con.execute("SET lock_configuration = true")

    rel = con.sql(query)
    if rel is None:  # a statement with no result set
        WORK_DIR.joinpath("result.json").write_text(json.dumps({"columns": [], "rows": []}))
        return 0
    table = rel.arrow()
    if hasattr(table, "read_all"):  # newer DuckDB returns a RecordBatchReader
        table = table.read_all()
    pq.write_table(table, WORK_DIR / "result.parquet")
    preview = table.slice(0, PREVIEW_ROWS).to_pylist()
    WORK_DIR.joinpath("result.json").write_text(
        json.dumps(
            {"columns": table.column_names, "row_count": table.num_rows, "rows": preview},
            default=to_json,
        )
    )
    print(f"{table.num_rows} rows")
    return 0


if __name__ == "__main__":
    sys.exit(main())
