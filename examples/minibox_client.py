"""A small client for the minibox API (Python standard library only).

    from minibox_client import Minibox
    mb = Minibox("http://localhost:8080", api_key="...")
    fid = mb.upload("sales.parquet")
    job = mb.run("sql", "select sum(amount) as total from data", [fid])
    print(job["status"], job["result"])

    # v2: a script for an administrator-approved profile (docs/profiles.md).
    # Numbers are exact both ways: pass Decimals, get Decimals back.
    from decimal import Decimal
    job = mb.run_profile("quant-demo", open("convert.py").read(),
                         parameters={"notional": Decimal("1000000.50")})
    print(job["status"], job["result"])

Run this file directly for a smoke test against a running deployment:

    python3 examples/minibox_client.py http://localhost:8080 KEY some.parquet
"""

from __future__ import annotations

import json
import math
import sys
import time
import urllib.error
import urllib.request
from decimal import Decimal

FINISHED = {"succeeded", "failed", "timeout", "error"}


def dumps_exact(value) -> str:
    """JSON with Decimals written exactly (json.dumps can't), ints at any size."""
    if isinstance(value, Decimal):
        if not value.is_finite():
            raise ValueError(f"{value!r} is not a JSON number")
        return str(value)
    if isinstance(value, float) and not math.isfinite(value):
        raise ValueError(f"{value!r} is not a JSON number")
    if isinstance(value, dict):
        return "{" + ",".join(json.dumps(str(k)) + ":" + dumps_exact(v) for k, v in value.items()) + "}"
    if isinstance(value, (list, tuple)):
        return "[" + ",".join(dumps_exact(v) for v in value) + "]"
    return json.dumps(value, ensure_ascii=False)


def loads_exact(raw: bytes):
    """Parse a response keeping every digit: fractions become Decimals."""
    return json.loads(raw, parse_float=Decimal)


class MiniboxError(Exception):
    """An HTTP error from the API, with its status code and message."""

    def __init__(self, status: int, message: str):
        super().__init__(f"{status}: {message}")
        self.status = status
        self.message = message


class Minibox:
    def __init__(self, base_url: str, api_key: str | None = None, timeout: float = 60):
        self.base = base_url.rstrip("/")
        self.key = api_key
        self.timeout = timeout

    def _call(self, method: str, path: str, body: bytes | None = None, ctype: str = "application/json") -> bytes:
        req = urllib.request.Request(self.base + path, data=body, method=method)
        if self.key:
            req.add_header("Authorization", f"Bearer {self.key}")
        if body is not None:
            req.add_header("Content-Type", ctype)
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                msg = json.loads(raw)["error"]
            except (ValueError, KeyError, TypeError):
                msg = raw.decode(errors="replace")
            raise MiniboxError(e.code, msg) from None

    def upload(self, path: str) -> str:
        """Upload a Parquet file; returns its file_id (the SHA-256 of its bytes)."""
        with open(path, "rb") as f:
            out = self._call("POST", "/v1/files", f.read(), "application/octet-stream")
        return json.loads(out)["file_id"]

    def submit(self, kind: str, code: str, file_ids=(), timeout_s: int | None = None, names=None) -> str:
        """Queue a job; returns its job_id. `names` optionally maps file_id -> name under /input."""
        inputs = [{"file_id": f, **({"name": names[f]} if names and f in names else {})} for f in file_ids]
        body = {"kind": kind, "code": code, "inputs": inputs}
        if timeout_s is not None:
            body["timeout_s"] = timeout_s
        return json.loads(self._call("POST", "/v1/jobs", json.dumps(body).encode()))["job_id"]

    def wait(self, job_id: str, limit_s: float = 600) -> dict:
        """Long-poll until the job finishes; returns the full status document."""
        end = time.monotonic() + limit_s
        while True:
            job = json.loads(self._call("GET", f"/v1/jobs/{job_id}?wait=30"))
            if job["status"] in FINISHED:
                return job
            if time.monotonic() > end:
                raise TimeoutError(f"job {job_id} still {job['status']} after {limit_s}s")

    def run(self, kind: str, code: str, file_ids=(), timeout_s: int | None = None, names=None) -> dict:
        """Submit and wait."""
        return self.wait(self.submit(kind, code, file_ids, timeout_s, names))

    def download(self, job_id: str, path: str) -> bytes:
        """Fetch a file the job wrote to /work."""
        return self._call("GET", f"/v1/jobs/{job_id}/files/{path}")

    # ---- v2: profiles, any file format, exact numbers ----

    def upload_file(self, path: str) -> str:
        """Upload any file (Parquet, CSV, JSON, ...); returns its file_id."""
        with open(path, "rb") as f:
            out = self._call("POST", "/v2/files", f.read(), "application/octet-stream")
        return json.loads(out)["file_id"]

    def profiles(self) -> list[dict]:
        """The profiles this key may use (name, version, imports, datasets, timeouts)."""
        return json.loads(self._call("GET", "/v2/profiles"))["profiles"]

    def submit_profile(self, profile: str, script: str, parameters=None, inputs=None,
                       timeout_s: int | None = None, entrypoint: str = "main") -> str:
        """Queue a script for `profile`; returns its job_id. `inputs` maps a name
        under /input to a file_id (upload_file) or {"share_path": ...}.
        entrypoint "main" calls main(params); "script" runs a plain script."""
        body = {"profile": profile, "script": script, "parameters": parameters or {}}
        if entrypoint != "main":
            body["entrypoint"] = entrypoint
        if inputs:
            body["inputs"] = [
                {"name": n, **(v if isinstance(v, dict) else {"file_id": v})} for n, v in inputs.items()
            ]
        if timeout_s is not None:
            body["limits"] = {"timeout_s": timeout_s}
        return json.loads(self._call("POST", "/v2/jobs", dumps_exact(body).encode()))["job_id"]

    def wait_profile(self, job_id: str, limit_s: float = 600) -> dict:
        """Long-poll a v2 job; numbers in the result come back exact (Decimal / int)."""
        end = time.monotonic() + limit_s
        while True:
            job = loads_exact(self._call("GET", f"/v2/jobs/{job_id}?wait=30"))
            if job["status"] in FINISHED:
                return job
            if time.monotonic() > end:
                raise TimeoutError(f"job {job_id} still {job['status']} after {limit_s}s")

    def run_profile(self, profile: str, script: str, parameters=None, inputs=None,
                    timeout_s: int | None = None, entrypoint: str = "main") -> dict:
        """Submit a profile job and wait."""
        return self.wait_profile(self.submit_profile(profile, script, parameters, inputs, timeout_s, entrypoint))

    def download_v2(self, job_id: str, path: str) -> bytes:
        return self._call("GET", f"/v2/jobs/{job_id}/files/{path}")


if __name__ == "__main__":
    url, key, parquet = sys.argv[1:4]
    mb = Minibox(url, key)
    fid = mb.upload(parquet)
    job = mb.run("sql", "select count(*) as n from data", [fid])
    assert job["status"] == "succeeded", job
    print("sql:", job["result"]["rows"])
    job = mb.run("python", "import json; json.dump({'ok': 1}, open('/work/result.json', 'w'))\nopen('/work/a.txt', 'w').write('hi')")
    assert job["result"] == {"ok": 1} and mb.download(job["job_id"], "a.txt") == b"hi", job
    job = mb.run("python", "1/0")
    assert job["status"] == "failed" and "ZeroDivisionError" in job["stderr"], job
    try:
        mb.submit("ruby", "x")
        raise AssertionError("expected a 400")
    except MiniboxError as e:
        assert e.status == 400, e
    if any(p["name"] == "quant-demo" for p in mb.profiles()):
        convert = ("import QuantLib as qlib\ndef main(params):\n"
                   "    return params['notional'] * qlib.getCurve('EUR').getSpot('EURUSD')\n")
        job = mb.run_profile("quant-demo", convert, {"notional": Decimal("1000000.50")})
        assert job["status"] == "succeeded" and job["result"] == Decimal("1085000.542500"), job
        print("profile:", job["result"])
        job = mb.run_profile("quant-demo", "print('plain')", entrypoint="script")
        assert job["status"] == "succeeded" and job["logs"]["stdout"] == "plain\n", job
    print("client smoke test passed")
