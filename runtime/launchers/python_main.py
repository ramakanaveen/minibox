"""Launcher for the `python-main` adapter. Runs inside the sandbox.

Loads the submitted script (/job/script.py), calls its `main(params)` once
with the parameters from /job/params.json, and writes the return value to
/work/result.json. Returning None writes no result.

With --script (the `script` entrypoint) it instead runs the script top to
bottom as __main__, like `python script.py`: no main() is needed. Such a
script reads its parameters from /job/params.json if it wants them; a
/work/result.json it writes itself is the result.

Numbers are exact both ways, for financial and other exact work:
- in params, integers arrive as int (any size) and numbers with a fraction or
  exponent as decimal.Decimal, exactly as written (1.0850 -> Decimal('1.0850'));
- in the return value, int and Decimal are written exactly; float is written
  as Python's shortest round-trip repr. NaN and infinities are refused.

Exit codes: 0 success; 1 the script raised (its traceback is on stderr);
3 adapter error (no main(), or a return value that isn't JSON or is too big).
"""

import importlib.util
import json
import math
import runpy
import sys
import traceback
from decimal import Decimal

SCRIPT = "/job/script.py"
PARAMS = "/job/params.json"
RESULT = "/work/result.json"
MAX_RESULT_BYTES = 1 << 20
ADAPTER_ERROR = 3


def adapter_error(msg):
    print(f"minibox python-main: {msg}", file=sys.stderr)
    return ADAPTER_ERROR


class NotJSON(ValueError):
    pass


def encode(value, out):
    """Append the JSON text for value to out; Decimals as exact numbers."""
    if value is None:
        out.append("null")
    elif value is True:
        out.append("true")
    elif value is False:
        out.append("false")
    elif isinstance(value, int):
        out.append(int.__repr__(value))
    elif isinstance(value, float):
        if not math.isfinite(value):
            raise NotJSON(f"{value!r} is not a JSON number")
        out.append(float.__repr__(value))
    elif isinstance(value, Decimal):
        if not value.is_finite():
            raise NotJSON(f"{value!r} is not a JSON number")
        out.append(str(value))  # e.g. 1085000.0000, 1E+5, -0.0001: valid JSON numbers
    elif isinstance(value, str):
        out.append(json.dumps(value, ensure_ascii=False))
    elif isinstance(value, (list, tuple)):
        out.append("[")
        for i, item in enumerate(value):
            if i:
                out.append(",")
            encode(item, out)
        out.append("]")
    elif isinstance(value, dict):
        out.append("{")
        for i, (k, v) in enumerate(value.items()):
            if not isinstance(k, str):
                raise NotJSON(f"object keys must be strings, not {type(k).__name__} ({k!r})")
            if i:
                out.append(",")
            out.append(json.dumps(k, ensure_ascii=False))
            out.append(":")
            encode(v, out)
        out.append("}")
    else:
        raise NotJSON(f"{type(value).__name__} is not JSON")


def run_script():
    """The `script` entrypoint: run the file as __main__; its exit status is the job's."""
    sys.argv = [SCRIPT]
    try:
        runpy.run_path(SCRIPT, run_name="__main__")
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc()
        return 1
    return 0


def main():
    if sys.argv[1:] == ["--script"]:
        return run_script()
    # Parameters are bounded (64 KiB) before they get here, so long integers are safe to parse.
    sys.set_int_max_str_digits(0)
    with open(PARAMS, encoding="utf-8") as f:
        params = json.load(f, parse_float=Decimal)

    spec = importlib.util.spec_from_file_location("__minibox_script__", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    try:
        spec.loader.exec_module(module)
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc()
        return 1
    entry = getattr(module, "main", None)
    if not callable(entry):
        return adapter_error("the script must define a function main(params)")

    try:
        value = entry(params)
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc()
        return 1

    if value is None:
        return 0
    try:
        parts = []
        encode(value, parts)
        encoded = "".join(parts).encode("utf-8")
    except NotJSON as e:
        return adapter_error(
            f"main() returned a value that isn't plain JSON ({e}); "
            "return dicts, lists, strings, int, float, Decimal, booleans or None"
        )
    except RecursionError:
        return adapter_error("main() returned a value nested too deeply (or containing itself)")
    if len(encoded) > MAX_RESULT_BYTES:
        return adapter_error(
            f"main() returned {len(encoded)} bytes of JSON; the limit is {MAX_RESULT_BYTES}"
            " (write large results to a file in /work instead)"
        )
    with open(RESULT, "wb") as f:
        f.write(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
