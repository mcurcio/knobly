#!/usr/bin/env python3
"""Runs the shared conformance driver against the Rust adapter, over every corpus, and holds the result to
rust/conformance/expected-failures.txt: it fails when a case outside the list fails, or a listed case passes.

    python3 rust/conformance/check.py [ADAPTER]    (default: rust/conformance/target/release/knobly-adapter)
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
LINE = re.compile(r"^(ok|not ok) \d+ - (\S+)")


def main(argv: list[str]) -> int:
    adapter = argv[0] if argv else str(HERE / "target" / "release" / "knobly-adapter")
    expected = {
        line.strip()
        for line in (HERE / "expected-failures.txt").read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.startswith("#")
    }
    run = subprocess.run(
        [sys.executable, str(REPO / "conformance" / "driver" / "run.py"), "--", adapter],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
    )
    print(run.stdout, end="")
    print(run.stderr, end="", file=sys.stderr)
    results = {m.group(2): m.group(1) == "ok" for m in map(LINE.match, run.stdout.splitlines()) if m}
    if not results:
        print("check.py: the driver ran no case", file=sys.stderr)
        return 1
    unexpected = sorted(name for name, passed in results.items() if not passed and name not in expected)
    now_passing = sorted(name for name in expected if results.get(name))
    missing = sorted(name for name in expected if name not in results)
    for name in unexpected:
        print(f"check.py: {name} failed and is not in expected-failures.txt")
    for name in now_passing:
        print(f"check.py: {name} passes now: take it off expected-failures.txt")
    for name in missing:
        print(f"check.py: {name} is listed but the driver has no such case")
    failed = len(expected) - len(now_passing) - len(missing)
    print(f"# {len(results)} cases: {failed} expected failures (expected-failures.txt), {len(unexpected)} unexpected")
    return 1 if unexpected or now_passing or missing else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
