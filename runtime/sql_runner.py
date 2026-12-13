"""Runs a DuckDB SQL job inside the sandbox.

Usage: python -I -B sql_runner.py /job/query.sql [INPUT_NAME ...]

Inputs: each INPUT_NAME (a file or directory in /input) becomes a view named
after it (see `view_name`), in the order given. The first input is also the
view `data`. Without names (manual use), every entry of /input is used, sorted.

Output:
- /work/result.parquet: the full result, streamed batch by batch, so large
  results never have to fit in memory;
- /work/result.json: {"columns", "types", "row_count", "rows", "rows_truncated"}
  where "rows" holds at most PREVIEW_ROWS rows and PREVIEW_BYTES of JSON.

Values in result.json are exact: whole-number DECIMAL/HUGEINT values become
JSON integers, fractional DECIMAL values become strings with every digit
("1234.5600"), non-finite floats become "NaN"/"Infinity"/"-Infinity", dates
and times ISO strings, and bytes hex.
"""

import datetime
import decimal
import json
import math
import pathlib
import re
import sys
import uuid

import duckdb
import pyarrow.parquet as pq

PREVIEW_ROWS = 1000
PREVIEW_BYTES = 900_000  # the API returns result.json only up to 1 MiB
BATCH_ROWS = 65_536
INPUT_DIR = pathlib.Path("/input")
WORK_DIR = pathlib.Path("/work")


class InputError(Exception):
    pass


def jsonable(v):
    """A JSON-safe, lossless version of a value from a result row."""
    if v is None or isinstance(v, (bool, int, str)):
        return v
    if isinstance(v, float):
        if math.isfinite(v):
            return v
        return "NaN" if math.isnan(v) else ("Infinity" if v > 0 else "-Infinity")
    if isinstance(v, decimal.Decimal):
        if not v.is_finite():
            return str(v)
        return int(v) if v == v.to_integral_value() else format(v, "f")
    if isinstance(v, (datetime.date, datetime.datetime, datetime.time)):
        return v.isoformat()
    if isinstance(v, datetime.timedelta):
        return str(v)
    if isinstance(v, (bytes, bytearray)):
        return bytes(v).hex()
    if isinstance(v, uuid.UUID):
        return str(v)
    if isinstance(v, dict):
        return {str(k): jsonable(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [jsonable(x) for x in v]
    return str(v)


def view_name(file_name: str) -> str:
    """View name for an input. Keep in sync with sql_view_name in crates/service/src/model.rs."""
    name = re.sub(r"[^A-Za-z0-9_]", "_", file_name.split(".")[0]) or "input"
    return name if not name[0].isdigit() else f"t_{name}"


def plan_views(names):
    """[(view, name)] for the inputs, in order; `data` is reserved for the first.
    DuckDB identifiers are case-insensitive, so collisions are checked case-folded."""
    views, seen = [], {}
    for i, n in enumerate(names):
        v = view_name(n)
        key = v.casefold()
        if key == "data" and i > 0:
            raise InputError(f"input {n!r} would be the view `data`, which is reserved for the first input")
        if key in seen:
            raise InputError(f"inputs {seen[key]!r} and {n!r} would both be the view `{v}`")
        seen[key] = n
        views.append((v, n))
    return views


def source_sql(path: pathlib.Path) -> str:
    target = f"{path}/**/*.parquet" if path.is_dir() else str(path)
    return "read_parquet('" + target.replace("'", "''") + "')"


def write_results(rel) -> int:
    reader = rel.to_arrow_reader(BATCH_ROWS)
    schema = reader.schema
    rows, size, truncated, count = [], 2, False, 0
    with pq.ParquetWriter(WORK_DIR / "result.parquet", schema) as writer:
        for batch in reader:
            writer.write_batch(batch)
            if not truncated:
                for row in batch.slice(0, PREVIEW_ROWS - len(rows)).to_pylist():
                    row = {k: jsonable(v) for k, v in row.items()}
                    row_size = len(json.dumps(row)) + 1
                    if len(rows) >= PREVIEW_ROWS or size + row_size > PREVIEW_BYTES:
                        truncated = True
                        break
                    rows.append(row)
                    size += row_size
            count += batch.num_rows
    truncated = truncated or count > len(rows)
    WORK_DIR.joinpath("result.json").write_text(
        json.dumps(
            {
                "columns": schema.names,
                "types": [str(t) for t in schema.types],
                "row_count": count,
                "rows": rows,
                "rows_truncated": truncated,
            },
            allow_nan=False,
        )
    )
    return count


def main() -> int:
    query = pathlib.Path(sys.argv[1]).read_text()
    names = sys.argv[2:] or (sorted(p.name for p in INPUT_DIR.iterdir()) if INPUT_DIR.exists() else [])
    try:
        views = plan_views(names)
    except InputError as e:
        print(f"sql_runner: {e}", file=sys.stderr)
        return 2
    con = duckdb.connect(":memory:", config={"enable_external_access": True})
    for view, name in views:
        con.execute(f'CREATE VIEW "{view}" AS SELECT * FROM {source_sql(INPUT_DIR / name)}')
    if views and views[0][0].casefold() != "data":
        con.execute(f"CREATE VIEW data AS SELECT * FROM {source_sql(INPUT_DIR / views[0][1])}")
    # Lock DuckDB down before running user SQL: files only under /input, no
    # extensions or network. (The sandbox enforces this too; this is a second layer.)
    con.execute("SET allowed_directories = ['/input/']")
    con.execute("SET enable_external_access = false")
    con.execute("SET lock_configuration = true")

    rel = con.sql(query)
    if rel is None:  # a statement with no result set
        WORK_DIR.joinpath("result.json").write_text(
            json.dumps({"columns": [], "types": [], "row_count": 0, "rows": [], "rows_truncated": False})
        )
        return 0
    print(f"{write_results(rel)} rows")
    return 0


if __name__ == "__main__":
    sys.exit(main())
