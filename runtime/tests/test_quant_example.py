"""The quant example's committed wheel must match the fixture library's source."""

import pathlib
import zipfile

import pytest

QUANT = pathlib.Path(__file__).resolve().parents[2] / "examples" / "quant"


def test_the_committed_fixture_wheel_matches_its_source():
    (wheel,) = (QUANT / "profile" / "wheels").glob("quantlib_fixture-*.whl")
    source = (QUANT / "fixture" / "QuantLib" / "__init__.py").read_bytes()
    with zipfile.ZipFile(wheel) as z:
        assert z.read("QuantLib/__init__.py") == source, (
            "examples/quant/fixture changed: rebuild the wheel "
            "(cd examples/quant/fixture && uv build --wheel -o ../profile/wheels), then uv lock"
        )
    lock = (QUANT / "profile" / "uv.lock").read_text()
    assert wheel.name in lock, "uv.lock must pin the committed wheel"


def test_the_fixture_wheel_is_not_ignored_by_git():
    # `uv build -o DIR` writes DIR/.gitignore containing "*", which would
    # silently leave the wheel out of commits (and break builds from a clean checkout).
    import shutil
    import subprocess

    (wheel,) = (QUANT / "profile" / "wheels").glob("quantlib_fixture-*.whl")
    assert not (wheel.parent / ".gitignore").exists(), "delete the .gitignore uv build created"
    repo = QUANT.parents[1]
    if shutil.which("git") is None or not (repo / ".git").exists():
        pytest.skip("not in a git checkout")
    ignored = subprocess.run(
        ["git", "-c", "safe.directory=*", "check-ignore", "-q", str(wheel)], cwd=repo
    ).returncode
    assert ignored == 1, f"{wheel} is ignored by git: it must be committed"
