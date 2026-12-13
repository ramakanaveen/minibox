"""Value trades (CSV) at closing prices (Parquet) and total them by desk.

An ordinary data script for the `tables-demo` profile: no quant library, no
SQL. Inputs, named by the job:
  /input/trades.csv      trade_id,desk,symbol,quantity
  /input/prices.parquet  symbol, close (decimal128)
Parameters: {"min_value": <number>} (optional) keeps only trades worth at least that.
Writes /work/out/valued.parquet and /work/out/by_desk.csv; returns the totals.
Prices are decimals, so every value and total is exact.
"""

import os

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.csv as pacsv
import pyarrow.parquet as pq


def main(params):
    trades = pacsv.read_csv("/input/trades.csv")
    prices = pq.read_table("/input/prices.parquet")
    priced = trades.join(prices, "symbol", join_type="inner")
    qty = pc.cast(priced["quantity"], pa.decimal128(19, 0))
    valued = priced.append_column("value", pc.multiply(qty, priced["close"]))
    floor = params.get("min_value")
    if floor is not None:
        valued = valued.filter(pc.greater_equal(valued["value"], pa.scalar(floor, valued["value"].type)))
    valued = valued.sort_by("trade_id")

    os.makedirs("/work/out", exist_ok=True)
    pq.write_table(valued, "/work/out/valued.parquet")
    by_desk = valued.group_by("desk").aggregate([("value", "sum"), ("trade_id", "count")]).sort_by("desk")
    pacsv.write_csv(by_desk, "/work/out/by_desk.csv")

    unpriced = sorted(set(trades["symbol"].to_pylist()) - set(prices["symbol"].to_pylist()))
    print(f"{trades.num_rows} trades, {valued.num_rows} valued, unpriced symbols: {unpriced}")
    return {
        "trades": trades.num_rows,
        "valued": valued.num_rows,
        "unpriced": unpriced,
        "by_desk": {d: v for d, v in zip(by_desk["desk"].to_pylist(), by_desk["value_sum"].to_pylist())},
        "total": pc.sum(valued["value"]).as_py() if valued.num_rows else 0,
    }
