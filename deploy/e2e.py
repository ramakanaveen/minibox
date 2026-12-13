"""End-to-end driver for deploy/e2e.sh (standard library only).

Uploads a Parquet file, runs 50 mixed jobs in parallel, then kills the worker
running a job and checks the job is re-queued and still completes."""

import concurrent.futures as cf
import json
import os
import subprocess
import sys
import time
import urllib.request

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
