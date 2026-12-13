"""End-to-end driver for deploy/e2e.sh (standard library only).

Uploads a Parquet file, runs 50 mixed jobs in parallel, runs profile jobs
(v2) with exact numbers and format-neutral uploads, then kills the worker
running a job and checks the job is re-queued and still completes."""

import concurrent.futures as cf
import json
import os
import subprocess
import sys
import time
import urllib.request
from decimal import Decimal

API = os.environ["API"]
KEY = os.environ["API_KEYS"]
PROJECT = os.environ["PROJECT"]
EXPECTED_TOTAL = 49_500_000  # sum(i % 100 for i in range(1_000_000))


def call(method, path, body=None, ctype="application/json"):
    req = urllib.request.Request(API + path, data=body, method=method)
    req.add_header("Authorization", f"Bearer {KEY}")
    if body is not None:
        req.add_header("Content-Type", ctype)
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.loads(r.read())


def call_exact(method, path, body=None, ctype="application/json"):
    """Like call, but numbers with a fraction parse as exact Decimals."""
    req = urllib.request.Request(API + path, data=body, method=method)
    req.add_header("Authorization", f"Bearer {KEY}")
    if body is not None:
        req.add_header("Content-Type", ctype)
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.loads(r.read(), parse_float=Decimal)


CONVERT = (
    "import QuantLib as qlib\n"
    "def main(params):\n"
    "    usd = params['notional'] * qlib.getCurve('EUR').getSpot('EURUSD')\n"
    "    return {'usd': usd, 'n': params['n']}\n"
)


def profile_jobs():
    print("== profile jobs (v2)")
    names = [p["name"] for p in call("GET", "/v2/profiles")["profiles"]]
    assert "quant-demo" in names, names
    # Raw JSON body: neither number survives a float.
    body = ('{"profile":"quant-demo","parameters":{"notional":1000000.50,"n":18446744073709551617},'
            '"script":' + json.dumps(CONVERT) + "}").encode()
    ids = [call("POST", "/v2/jobs", body)["job_id"] for _ in range(12)]
    done = []
    for job_id in ids:
        end = time.time() + 180
        while time.time() < end:
            v = call_exact("GET", f"/v2/jobs/{job_id}?wait=20")
            if v["status"] not in ("queued", "running"):
                break
        done.append(v)
    bad = [v for v in done if v["status"] != "succeeded"
           or v["result"] != {"usd": Decimal("1085000.542500"), "n": 2**64 + 1}]
    for v in bad[:3]:
        print("FAILED", v)
    pins = {json.dumps(v["profile"], sort_keys=True, default=str) for v in done}
    print(f"{len(done) - len(bad)}/{len(done)} profile jobs exact; one pinned revision: {len(pins) == 1}")
    if bad or len(pins) != 1:
        sys.exit(1)
    # A CSV upload (not Parquet) read by an ordinary script that writes two files.
    fid = call("POST", "/v2/files", b"id,amount\n1,10\n2,250\n", "text/csv")["file_id"]
    script = ("import csv\ndef main(params):\n"
              "    rows = list(csv.DictReader(open('/input/t.csv')))\n"
              "    open('/work/a.txt', 'w').write('a')\n"
              "    return sum(int(r['amount']) for r in rows)\n")
    job = call("POST", "/v2/jobs", json.dumps({"profile": "quant-demo", "script": script,
                                                "inputs": [{"file_id": fid, "name": "t.csv"}]}).encode())["job_id"]
    v = call_exact("GET", f"/v2/jobs/{job}?wait=30")
    if v["status"] != "succeeded" or v["result"] != 260 or len(v["outputs"]) != 2:
        print("FAILED csv job", v)
        sys.exit(1)
    print("CSV upload through /v2/files: ok")
    # The tables example: CSV trades valued at Parquet prices, exact decimal totals.
    tables = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "examples", "tables")
    ids = {n: call("POST", "/v2/files", open(os.path.join(tables, "data", n), "rb").read(),
                   "application/octet-stream")["file_id"] for n in ("trades.csv", "prices.parquet")}
    body = json.dumps({"profile": "tables-demo", "script": open(os.path.join(tables, "value_trades.py")).read(),
                       "inputs": [{"file_id": f, "name": n} for n, f in ids.items()]}).encode()
    job = call("POST", "/v2/jobs", body)["job_id"]
    v = call_exact("GET", f"/v2/jobs/{job}?wait=30")
    if v["status"] != "succeeded" or v["result"]["total"] != Decimal("217178.1250"):
        print("FAILED tables job", v)
        sys.exit(1)
    print("CSV + Parquet tables job: total", v["result"]["total"])
    # A plain script (no main()) through the script entrypoint.
    job = call("POST", "/v2/jobs", json.dumps({"profile": "tables-demo", "entrypoint": "script",
                                                "script": "import pyarrow; print(pyarrow.__version__)"}).encode())["job_id"]
    v = call("GET", f"/v2/jobs/{job}?wait=30")
    if v["status"] != "succeeded" or not v["logs"]["stdout"].strip():
        print("FAILED plain script", v)
        sys.exit(1)
    print("plain script: ok")


def submit(kind, code, fid, **kw):
    return call("POST", "/v1/jobs", json.dumps({"kind": kind, "code": code, "inputs": [{"file_id": fid}], **kw}).encode())["job_id"]


def wait(job_id, limit=180):
    end = time.time() + limit
    while time.time() < end:
        v = call("GET", f"/v1/jobs/{job_id}?wait=20")
        if v["status"] not in ("queued", "running"):
            return v
    raise TimeoutError(job_id)


def total_of(v):
    r = v.get("result") or {}
    if "total" in r:
        return r["total"]
    if r.get("rows"):
        return r["rows"][0]["total"]
    return int(v.get("stdout", "0").strip() or 0)


JOBS = {
    "python": 'import polars as pl, json\ndf = pl.read_parquet("/input/data.parquet")\njson.dump({"total": int(df["amount"].sum())}, open("/work/result.json", "w"))\n',
    "sql": "select sum(amount) as total from data",
    "shell": "cat > /tmp/t.py <<'EOF'\nimport duckdb\nprint(duckdb.sql(\"select sum(amount) from '/input/data.parquet'\").fetchall()[0][0])\nEOF\npython /tmp/t.py\n",
}


def main():
    fid = call("POST", "/v1/files", open(sys.argv[1], "rb").read(), "application/octet-stream")["file_id"]
    print("uploaded", fid)

    kinds = [list(JOBS)[i % 3] for i in range(50)]
    start = time.time()
    ids = [submit(k, JOBS[k], fid) for k in kinds]
    with cf.ThreadPoolExecutor(16) as pool:
        results = list(pool.map(wait, ids))
    bad = [(k, v) for k, v in zip(kinds, results) if v["status"] != "succeeded" or total_of(v) != EXPECTED_TOTAL]
    for k, v in bad[:3]:
        print("FAILED", k, json.dumps(v)[:800])
    workers = {v.get("worker") for v in results}
    print(f"{50 - len(bad)}/50 jobs correct in {time.time() - start:.1f}s across {len(workers)} workers")
    if bad:
        sys.exit(1)

    profile_jobs()

    print("== kill the worker running a job")
    job = submit("shell", "sleep 5; echo survived", fid, timeout_s=60)
    for _ in range(50):
        v = call("GET", f"/v1/jobs/{job}")
        if v["status"] == "running":
            break
        time.sleep(0.2)
    victim = v["worker"].rsplit("-", 1)[0]  # worker id = <hostname>-<random>; hostname = container id
    subprocess.run(["docker", "kill", victim], check=True, capture_output=True)
    print("killed container", victim, "while it ran", job)
    v = wait(job)
    print("status:", v["status"], "attempts:", v.get("attempts"), "stdout:", v.get("stdout", "").strip())
    if v["status"] != "succeeded" or v.get("attempts", 0) < 2 or v["worker"].startswith(victim):
        sys.exit(1)
    print("== e2e passed")


main()
