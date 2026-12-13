"""The tables example's committed Parquet file matches its generator and is tracked by git."""

import importlib.util
import pathlib
import shutil
import subprocess
from decimal import Decimal

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

TABLES = pathlib.Path(__file__).resolve().parents[2] / "examples" / "tables"
PRICES = TABLES / "data" / "prices.parquet"


def test_prices_match_their_generator():
    spec = importlib.util.spec_from_file_location("make_prices", TABLES / "make_prices.py")
    source = spec.loader.get_data(spec.origin).decode()
    namespace = {}
    # Only the PRICES literal, not the write at the end.
    exec(source.split("table = ")[0], namespace)
    table = pq.read_table(PRICES)
    assert table.schema.field("close").type == pa.decimal128(12, 4)
    got = dict(zip(table["symbol"].to_pylist(), table["close"].to_pylist()))
    assert got == {k: Decimal(v) for k, v in namespace["PRICES"].items()}, (
        "examples/tables/make_prices.py changed: rerun it"
    )


def test_prices_are_not_ignored_by_git():
    repo = TABLES.parents[1]
    if shutil.which("git") is None or not (repo / ".git").exists():
        pytest.skip("not in a git checkout")
    ignored = subprocess.run(["git", "-c", "safe.directory=*", "check-ignore", "-q", str(PRICES)], cwd=repo).returncode
    assert ignored == 1, f"{PRICES} is ignored by git (*.parquet): it must be committed"
