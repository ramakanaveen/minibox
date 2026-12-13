#!/bin/bash
# End-to-end check of the docker compose deployment: build, start 3 workers,
# run 50 jobs over a 1M-row file, kill a worker mid-job. Needs docker + python3.
# With NFS_SERVER (and NFS_EXPORT) set, the data volume and queue are on NFS.
set -euo pipefail
cd "$(dirname "$0")"
export API_KEYS=e2e-key API_PORT=${API_PORT:-18080} PROJECT=minibox-e2e
export MINIBOX_TARGET=runtime-demo   # the runtime image plus the quant-demo profile
export API=http://localhost:$API_PORT
DC=(docker compose -p "$PROJECT" -f docker-compose.yml)
if [ -n "${NFS_SERVER:-}" ]; then
  DC+=(-f docker-compose.nfs.yml)
  echo "== data volume on NFS: $NFS_SERVER:${NFS_EXPORT:-/srv/minibox}"
fi
TMP=$(mktemp -d)
cleanup() { "${DC[@]}" down -v >/dev/null 2>&1 || true; rm -rf "$TMP"; }
trap cleanup EXIT

echo "== build and start (3 workers)"
"${DC[@]}" up -d --build --scale worker=3 >/dev/null
for _ in $(seq 1 60); do curl -fs "$API/healthz" >/dev/null && break; sleep 1; done
curl -fs "$API/healthz"; echo

echo "== make a 1M-row Parquet file"
docker run --rm --user "$(id -u):$(id -g)" -v "$TMP":/out --entrypoint /opt/runtime/.venv/bin/python minibox:latest -c "
import polars as pl; n=1_000_000
pl.DataFrame({'region': ['north','south','east','west']*(n//4), 'amount': [i%100 for i in range(n)]}).write_parquet('/out/sales.parquet')"

python3 e2e.py "$TMP/sales.parquet"

echo "== example client (examples/minibox_client.py)"
python3 ../examples/minibox_client.py "$API" "$API_KEYS" "$TMP/sales.parquet"
