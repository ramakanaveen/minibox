"""Tests for the python-main launcher (runtime/launchers/python_main.py)."""

import importlib.util
import json
import pathlib

import pytest

LAUNCHER = pathlib.Path(__file__).resolve().parent.parent / "launchers" / "python_main.py"


@pytest.fixture
def launch(tmp_path, monkeypatch):
    spec = importlib.util.spec_from_file_location("python_main", LAUNCHER)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    def run(script, params=None, raw_params=None):
        (tmp_path / "script.py").write_text(script)
        if raw_params is None:
            raw_params = json.dumps(params or {})
        (tmp_path / "params.json").write_text(raw_params)
        monkeypatch.setattr(mod, "SCRIPT", str(tmp_path / "script.py"))
        monkeypatch.setattr(mod, "PARAMS", str(tmp_path / "params.json"))
        monkeypatch.setattr(mod, "RESULT", str(tmp_path / "result.json"))
        code = mod.main()
        result = tmp_path / "result.json"
        return code, (json.loads(result.read_text()) if result.exists() else None)

    run.mod = mod
    run.result_text = lambda: (tmp_path / "result.json").read_text()
    return run


def test_return_value_becomes_the_result(launch):
    code, result = launch(
        "from decimal import Decimal\n"
        "def main(params):\n"
        "    return {'USDNotional': str(params['notional'] * Decimal('1.0850'))}\n",
        {"notional": 1000000},
    )
    assert code == 0
    assert result == {"USDNotional": "1085000.0000"}


def test_params_arrive_exactly(launch):
    tricky = {"text": "quotes \" ' and\nnewlines; $(rm -rf /) `x`", "n": [1, 2.5, None, True]}
    code, result = launch("def main(params):\n    return params\n", tricky)
    assert (code, result) == (0, tricky)


def test_none_writes_no_result(launch):
    assert launch("def main(params):\n    print('hi')\n") == (0, None)


def test_exceptions_fail_with_a_traceback(launch, capsys):
    code, result = launch("def main(params):\n    raise ValueError('bad curve')\n")
    assert (code, result) == (1, None)
    assert "ValueError: bad curve" in capsys.readouterr().err


def test_errors_at_import_time_fail_too(launch, capsys):
    code, _ = launch("import no_such_module_here\n")
    assert code == 1
    assert "no_such_module_here" in capsys.readouterr().err


def test_missing_main_is_an_adapter_error(launch, capsys):
    code, _ = launch("x = 1\n")
    assert code == launch.mod.ADAPTER_ERROR
    assert "main(params)" in capsys.readouterr().err


@pytest.mark.parametrize(
    "value",
    [
        "{1, 2}",
        "object()",
        "__import__('decimal').Decimal('NaN')",
        "[__import__('decimal').Decimal('-Infinity')]",
        "float('nan')",
        "{'x': float('inf')}",
        "{1: 'int keys would silently become strings'}",
    ],
)
def test_non_json_returns_are_adapter_errors(launch, capsys, value):
    code, result = launch(f"def main(params):\n    return {value}\n")
    assert (code, result) == (launch.mod.ADAPTER_ERROR, None)
    assert "isn't plain JSON" in capsys.readouterr().err


def test_oversized_results_are_refused(launch, capsys):
    code, result = launch("def main(params):\n    return 'x' * (2 << 20)\n")
    assert (code, result) == (launch.mod.ADAPTER_ERROR, None)
    assert "limit" in capsys.readouterr().err


# Numbers must never be rounded: financial parameters and results are exact.
EXACT = '{"n": 18446744073709551617, "d": 1.08500000000000000000000001, "e": -1.5E-30, "f": 0.1}'


def test_params_keep_every_digit(launch):
    code, _ = launch(
        "from decimal import Decimal\n"
        "def main(params):\n"
        "    assert params['n'] == 2**64 + 1 and type(params['n']) is int\n"
        "    assert params['d'] == Decimal('1.08500000000000000000000001')\n"
        "    assert type(params['f']) is Decimal and params['f'] == Decimal('0.1')\n"
        "    return params\n",
        raw_params=EXACT,
    )
    assert code == 0
    assert launch.result_text() == EXACT.replace(" ", "")


def test_decimal_arithmetic_on_params_is_exact(launch):
    code, result = launch(
        "from decimal import Decimal\n"
        "def main(params):\n"
        "    return {'usd': params['notional'] * Decimal('1.0850')}\n",
        raw_params='{"notional": 1000000.50}',
    )
    assert code == 0
    assert launch.result_text() == '{"usd":1085000.542500}'


def test_huge_integers_round_trip(launch):
    big = "9" * 5000  # beyond Python's default 4300-digit conversion limit
    code, _ = launch("def main(params):\n    return params['n'] + 1\n", raw_params=f'{{"n": {big}}}')
    assert code == 0
    assert launch.result_text() == "1" + "0" * 5000


def test_floats_returned_by_scripts_round_trip(launch):
    code, _ = launch("def main(params):\n    return [0.1, 1e300, -2.5, 3]\n")
    assert code == 0
    assert launch.result_text() == "[0.1,1e+300,-2.5,3]"


def test_self_containing_results_are_adapter_errors(launch, capsys):
    code, result = launch("def main(params):\n    x = []\n    x.append(x)\n    return x\n")
    assert (code, result) == (launch.mod.ADAPTER_ERROR, None)
    assert "nested too deeply" in capsys.readouterr().err


# ---- the `script` entrypoint: plain scripts, no main() ----


@pytest.fixture
def plain(launch, monkeypatch):
    def run(script, raw_params="{}"):
        monkeypatch.setattr("sys.argv", ["launcher.py", "--script"])
        return launch(script, raw_params=raw_params)

    return run


def test_plain_scripts_run_top_to_bottom_without_main(plain, capsys):
    code, result = plain("print('hello from', __name__)\n")
    assert (code, result) == (0, None)
    assert capsys.readouterr().out == "hello from __main__\n"


def test_plain_scripts_read_params_and_may_write_a_result(plain, tmp_path):
    # In the sandbox these are /job/params.json and /work/result.json.
    script = (
        "import json\nfrom decimal import Decimal\n"
        f"p = json.load(open({str(tmp_path / 'params.json')!r}), parse_float=Decimal)\n"
        f"open({str(tmp_path / 'result.json')!r}, 'w').write(str(p['x'] * 2))\n"
    )
    code, _ = plain(script, '{"x": 0.1000000000000000000001}')
    assert code == 0
    assert (tmp_path / "result.json").read_text() == "0.2000000000000000000002"


def test_plain_script_failures_and_exit_codes(plain, capsys):
    code, _ = plain("1/0\n")
    assert code == 1 and "ZeroDivisionError" in capsys.readouterr().err
    with pytest.raises(SystemExit) as e:
        plain("import sys\nsys.exit(7)\n")
    assert e.value.code == 7


def test_a_main_function_is_not_called_by_the_script_entrypoint(plain):
    code, result = plain("def main(params):\n    return 1\n")
    assert (code, result) == (0, None)


def test_adapter_errors_end_stderr_with_the_launcher_line(launch, capsys):
    # boxd treats exit 3 as an adapter error only with this as the last stderr line.
    code, _ = launch("import sys\nprint('noise', file=sys.stderr)\n")
    assert code == 3
    assert capsys.readouterr().err.rstrip("\n").splitlines()[-1].startswith("minibox python-main: ")
