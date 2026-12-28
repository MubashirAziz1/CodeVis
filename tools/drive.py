#!/usr/bin/env python3
"""Drive the real viewer from scripts of a person's steps and check what it shows.

    python tools/drive.py suite [--only TEXT]... [--jobs N]   every script, in a table
    python tools/drive.py run SCRIPT [-- VIEW ARGS]           one script
    python tools/drive.py check                               the names in every script

The scripts in `tools/scripts/` are the original's for its demo, put to this one's
(`orders::place` is `orders.place`); docs/harness.md lists the steps and the checks the
viewer runs on each picture. A `#! CHECK: why` line in a script names a check known to
fail on its map. A session draws offscreen, into target/drive/NAME: a PNG
and a JSON per `snap`, session.json and checks.json.

This is the original's `tools/drive` cut down to what does not need macOS: without its
`live`, `idle` and `shot`, its memory guard, and the `look` check of a picture's pixels.
`--exe` drives another build of the viewer, such as the original's.
"""

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
SCRIPTS = HERE / "tools" / "scripts"
SESSIONS = HERE / "target" / "drive"
# Seconds a session may take: a base, more per step, a cap.
BASE, PER_STEP, MOST = 60, 12, 480


def viewer() -> Path:
    name = "codeviz-py.exe" if os.name == "nt" else "codeviz-py"
    built = [HERE / "target" / kind / name for kind in ("release", "debug")]
    built = [path for path in built if path.exists()]
    if not built:
        sys.exit("codeviz-py is not built: run `cargo build --release -p codeviz-py`")
    return max(built, key=lambda path: path.stat().st_mtime)


def view_args(script: Path) -> list[str]:
    for line in script.read_text(encoding="utf-8").splitlines():
        if line.startswith("#:"):
            return shlex.split(line[2:])
    sys.exit(f"{script}: no `#: view DATA [FLAGS]` line, and no arguments after `--`")


def known(script: Path) -> list[str]:
    """The checks a script says fail on its map, on a `#! CHECK: why` line each."""
    lines = script.read_text(encoding="utf-8").splitlines()
    return [line[2:].partition(":")[0].strip() for line in lines if line[:2] == "#!"]


def drive(exe: Path, cwd: Path, script: Path, args: list[str]) -> dict:
    """Runs one session; returns the checks the viewer wrote, or what went wrong."""
    out = SESSIONS / script.stem
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    text = script.read_text(encoding="utf-8")
    steps = sum(1 for line in text.splitlines() if line.strip() and line[0] != "#")
    limit = min(MOST, BASE + PER_STEP * steps)
    log = out / "viewer.log"
    command = [exe, *args, "--script", script.resolve(), "--screenshot", out]
    with log.open("w", encoding="utf-8") as sink:
        try:
            done = subprocess.run(
                command, cwd=cwd, stdout=sink, stderr=subprocess.STDOUT, timeout=limit
            )
        except subprocess.TimeoutExpired:
            return {"error": f"still running after {limit} s; see {log}"}
    checks = out / "checks.json"
    if done.returncode or not checks.exists():
        lines = log.read_text(encoding="utf-8", errors="replace").splitlines()
        said = [line for line in lines if " INFO " not in line and " WARN " not in line]
        return {"error": f"exit {done.returncode}: " + "\n".join(said[-10:])}
    result = json.loads(checks.read_text(encoding="utf-8"))
    failed = {name for name, check in result["checks"].items() if not check["pass"]}
    result["known"] = sorted(failed.intersection(known(script)))
    if failed == set(result["known"]) and not result["failed_steps"]:
        result["ok"] = True
    return result


def trouble(result: dict) -> list[str]:
    """What failed in a session, a line each."""
    if "error" in result:
        return [result["error"]]
    lines = [
        f"line {step.get('line')} `{step.get('do')}`: {'; '.join(step.get('trouble') or [])}"
        for step in result.get("failed_steps", [])
    ]
    for name, check in result.get("checks", {}).items():
        if not check.get("pass") and name not in result["known"]:
            where = check.get("failed_in", [])
            first = next((result["snaps"][snap].get(name) for snap in where), None)
            lines.append(f"check {name} in {', '.join(where)}: {json.dumps(first)[:300]}")
    return lines


def report(script: Path, result: dict) -> bool:
    expects = result.get("expects", [])
    held = sum(bool(expect.get("ok")) for expect in expects)
    checks = result.get("checks", {})
    passed = sum(bool(check.get("pass")) for check in checks.values())
    print(
        f"{'PASS' if result.get('ok') else 'FAIL'}  {script.stem:24}"
        f"{len(result.get('snaps', {})):3} pictures  {held}/{len(expects)} expects  "
        f"{passed}/{len(checks)} checks"
        + "".join(f"  (known: {name})" for name in result.get("known", []))
    )
    for line in trouble(result):
        print(f"      {line}")
    return bool(result.get("ok"))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("command", choices=("suite", "run", "check"))
    parser.add_argument("script", nargs="?", type=Path)
    parser.add_argument("--only", action="append", default=[], metavar="TEXT")
    parser.add_argument("--jobs", type=int, default=3, help="sessions at once")
    parser.add_argument("--exe", type=Path, help="the viewer to drive")
    parser.add_argument("--cwd", type=Path, default=HERE, help="where to run it")
    parser.add_argument("--scripts", type=Path, default=SCRIPTS)
    argv, _, given = " ".join(map(shlex.quote, sys.argv[1:])).partition(" -- ")
    args = parser.parse_args(shlex.split(argv))
    exe = (args.exe or viewer()).resolve()

    if args.command == "run":
        if not args.script:
            parser.error("run needs a script")
        script = args.script.resolve()
        chosen = shlex.split(given) or view_args(script)
        return int(not report(script, drive(exe, args.cwd, script, chosen)))

    scripts = sorted(args.scripts.resolve().glob("*.txt"))
    if args.only:
        scripts = [path for path in scripts if any(text in path.stem for text in args.only)]
    if args.command == "check":
        failed = 0
        for script in scripts:
            command = [exe, *view_args(script), "--check-script", script]
            failed += bool(subprocess.run(command, cwd=args.cwd).returncode)
        print(f"{len(scripts) - failed} of {len(scripts)} scripts name what there is")
        return int(bool(failed))

    with ThreadPoolExecutor(max(1, args.jobs)) as pool:
        sessions = pool.map(
            lambda script: drive(exe, args.cwd, script, view_args(script)), scripts
        )
        passed = [report(script, result) for script, result in zip(scripts, sessions)]
    print(f"{sum(passed)} of {len(passed)} scripts pass")
    return int(not all(passed))


if __name__ == "__main__":
    sys.exit(main())
