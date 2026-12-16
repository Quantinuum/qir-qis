"""Smoke tests for `main.py` output handling."""

import subprocess
import sys

MAIN_TIMEOUT_SECONDS = 300


def run_main(*args: str) -> str:
    """Run `main.py` and return stdout."""
    try:
        proc = subprocess.run(  # noqa: S603
            [sys.executable, "main.py", *args],
            check=True,
            capture_output=True,
            text=True,
            timeout=MAIN_TIMEOUT_SECONDS,
        )
    except subprocess.CalledProcessError as exc:
        message = f"stdout:\n{exc.stdout}\n\nstderr:\n{exc.stderr}"
        raise AssertionError(message) from exc
    except subprocess.TimeoutExpired as exc:
        message = (
            f"timed out after {MAIN_TIMEOUT_SECONDS}s\n\n"
            f"stdout:\n{exc.stdout}\n\nstderr:\n{exc.stderr}"
        )
        raise AssertionError(message) from exc
    return proc.stdout


def run_main_spec(fixture: str) -> str:
    """Run `main.py --spec` on a fixture and return stdout."""
    return run_main("--spec", fixture)


def test_base_spec_output() -> None:
    """`base.ll` should emit baseline scalar results in spec format."""
    output = run_main_spec("tests/data/base.ll")
    assert "HEADER  schema_id       labeled" in output, output  # noqa: S101
    assert "OUTPUT  TUPLE   2       t0" in output, output  # noqa: S101
    assert "OUTPUT  RESULT  " in output, output  # noqa: S101
    assert "OUTPUT  RESULT_ARRAY" not in output, output  # noqa: S101


def test_base_plain_output() -> None:
    """`base.ll` should emit labeled non-spec output through `main.py`."""
    output = run_main("tests/data/base.ll")
    assert "'output_labeling_schema': 'labeled'" in output, output  # noqa: S101
    assert "USER:QIRTUPLE:t0" in output, output  # noqa: S101
    assert "USER:RESULT:r1" in output, output  # noqa: S101
    assert "USER:RESULT:r2" in output, output  # noqa: S101


def test_dynamic_result_array_spec_output() -> None:
    """`dynamic_result_array.ll` should emit spec-formatted result arrays."""
    output = run_main_spec("tests/data/dynamic_result_array.ll")
    assert "OUTPUT  RESULT_ARRAY    00      a0" in output, output  # noqa: S101
    assert "USER:RESULT_ARRAY" not in output, output  # noqa: S101


def test_dynamic_result_mixed_array_spec_output() -> None:
    """`dynamic_result_mixed_array_output.ll` should preserve the array label."""
    output = run_main_spec("tests/data/dynamic_result_mixed_array_output.ll")
    assert "OUTPUT  RESULT_ARRAY    00      mix0" in output, output  # noqa: S101
    assert "USER:RESULT_ARRAY" not in output, output  # noqa: S101


def test_static_result_array_spec_output() -> None:
    """Static IDs preserve array order, duplicates, and scalar output labels."""
    output = run_main_spec("tests/data/static_result_array.ll")
    assert "OUTPUT  RESULT_ARRAY    101     a0" in output, output  # noqa: S101
    assert "OUTPUT  RESULT  0       a0" in output, output  # noqa: S101


def test_dynamic_result_lifetimes_spec_output() -> None:
    """Results allocated inside loop helpers survive until caller release."""
    output = run_main_spec("tests/data/dynamic_result_lifetimes.ll")
    assert "OUTPUT  RESULT_ARRAY    10      life" in output, output  # noqa: S101


def test_writable_results_spec_output() -> None:
    """Every shot should preserve the written bits and their output labels."""
    for fixture, kind, bits, tag in (
        ("scalar", "RESULT", "1", "bit"),
        ("conditional", "RESULT", "1", "default"),
        ("static_id", "RESULT", "1", "slot"),
        ("dynamic_array", "RESULT_ARRAY", "10", "bits"),
    ):
        output = run_main_spec(f"tests/data/writable_{fixture}.ll")
        records = [
            line.split() for line in output.splitlines() if line.startswith("OUTPUT")
        ]
        assert records == [["OUTPUT", kind, bits, tag]] * 5, output  # noqa: S101


if __name__ == "__main__":
    test_base_spec_output()
    test_base_plain_output()
    test_dynamic_result_array_spec_output()
    test_dynamic_result_mixed_array_spec_output()
    test_static_result_array_spec_output()
    test_dynamic_result_lifetimes_spec_output()
    test_writable_results_spec_output()
