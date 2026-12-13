"""The example API client keeps numbers exact (examples/minibox_client.py)."""

import importlib.util
import pathlib
from decimal import Decimal

import pytest

CLIENT = pathlib.Path(__file__).resolve().parents[2] / "examples" / "minibox_client.py"
spec = importlib.util.spec_from_file_location("minibox_client", CLIENT)
client = importlib.util.module_from_spec(spec)
spec.loader.exec_module(client)


def test_requests_and_responses_keep_every_digit():
    value = {"notional": Decimal("1000000.50"), "n": 2**64 + 1, "l": [Decimal("1E-30"), "x", None, True]}
    text = client.dumps_exact(value)
    assert text == '{"notional":1000000.50,"n":18446744073709551617,"l":[1E-30,"x",null,true]}'
    assert client.loads_exact(text.encode()) == value


@pytest.mark.parametrize("bad", [Decimal("NaN"), Decimal("Infinity"), float("nan"), float("-inf")])
def test_non_numbers_are_refused(bad):
    with pytest.raises(ValueError):
        client.dumps_exact({"x": bad})


def test_profile_jobs_send_entrypoint_and_named_inputs_exactly():
    sent = []

    class Fake(client.Minibox):
        def _call(self, method, path, body=None, ctype="application/json"):
            sent.append((method, path, body))
            return b'{"job_id": "j1"}'

    mb = Fake("http://x")
    assert mb.submit_profile("p", "print(1)", {"n": Decimal("1.50")}, {"t.csv": "f1", "s.csv": {"share_path": "a/s.csv"}}) == "j1"
    mb.submit_profile("p", "print(1)", entrypoint="script", timeout_s=5)
    first, second = (b.decode() for _, _, b in sent)
    assert first == ('{"profile":"p","script":"print(1)","parameters":{"n":1.50},'
                     '"inputs":[{"name":"t.csv","file_id":"f1"},{"name":"s.csv","share_path":"a/s.csv"}]}')
    assert '"entrypoint":"script"' in second and '"limits":{"timeout_s":5}' in second
    assert all(p == "/v2/jobs" for _, p, _ in sent)
