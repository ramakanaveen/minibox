"""Writes data/prices.parquet (closing prices as exact decimals). Run with
any Python that has pyarrow, e.g. `uv run --with pyarrow python make_prices.py`."""

import pathlib
from decimal import Decimal

import pyarrow as pa
import pyarrow.parquet as pq

PRICES = {"ACME": "101.2550", "BUND": "131.0725", "INITECH": "18.4400", "TBOND": "97.9375"}

table = pa.table({
    "symbol": list(PRICES),
    "close": pa.array([Decimal(p) for p in PRICES.values()], pa.decimal128(12, 4)),
})
pq.write_table(table, pathlib.Path(__file__).with_name("data") / "prices.parquet")
