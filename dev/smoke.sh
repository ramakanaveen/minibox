#!/bin/bash
# Manual smoke run inside the dev container: Python, SQL and shell jobs over a 1M-row file.
# Usage (inside dev/shell.sh, after `cargo build --release`): dev/smoke.sh [extra minibox flags]
set -u
PY=/opt/runtime/.venv/bin/python; M=${MINIBOX:-/home/dev/target/release/minibox}; D=$(mktemp -d)
$PY -c "
import polars as pl
n=1_000_000
pl.DataFrame({'id': range(n), 'region': ['north','south','east','west']*(n//4), 'amount': [i%100 for i in range(n)]}).write_parquet('$D/sales.parquet')
"
cat > $D/main.py <<EOF
import polars as pl, duckdb, json, os, tempfile
df = pl.read_parquet("/input/data.parquet")
agg = df.group_by("region").agg(pl.col("amount").sum()).sort("region")
total = duckdb.connect().execute("select sum(amount) from read_parquet('/input/data.parquet')").fetchone()[0]
with tempfile.TemporaryFile() as t: t.write(b"x")
json.dump({"by_region": agg.to_dicts(), "total": total, "rows": df.height, "cpus": os.cpu_count()}, open("/work/result.json","w"))
print("done", df.height)
EOF
echo "--- python (polars + duckdb)"
time $M "$@" --input data.parquet=$D/sales.parquet --job $D/main.py --out $D/out -- python -I -B /job/main.py; echo "exit=$?"
cat $D/out/result.json; echo
echo "--- sql runner"
echo "select region, count(*) n, avg(amount) a from data group by 1 order by 1" > $D/q.sql
$M "$@" --input data.parquet=$D/sales.parquet --job query.sql=$D/q.sql --out $D/out2 -- python -I -B /opt/runtime/sql_runner.py /job/query.sql; echo "exit=$?"
ls $D/out2; head -c 300 $D/out2/result.json; echo
echo "--- shell tools"
$M "$@" --input $D/sales.parquet -- sh -c "ls -la /input; awk 'BEGIN{print 1+1}'; touch /work/a && mv /work/a /work/b && ls /work; cp /etc/hosts /tmp/h && wc -l /tmp/h"; echo "exit=$?"
