#!/usr/bin/env python3
"""Compare this analyzer with the Rust original, on code written twice.

    python tools/parity.py [--rust PATH] [--python PATH] [--write]

Each case is one program in Rust and in Python. Both analyzers read their own half; the
two documents are put in one notation and compared function by function: which exist,
what starts them, and what each runs, in order, on which branch, and how it can end.

Differences that a rule covers (`new` is `__init__`) are in `plain` and `shape`. Others
the languages themselves make are listed with their reason in
`tools/parity.toml`. Anything else fails, and so does a listed difference that is gone.
`--write` prints what the file is missing, for a reason to be added by hand.

The crates taken over unchanged from the original are checked to still be unchanged.
The original is only read.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from collections.abc import Iterator
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
ORIGINAL = HERE.parent / "rust-code_vis"
SHARED = ("codeviz-ir", "codeviz-core", "codeviz-layout", "codeviz-viewer")
CASES = {
    "journeys": (
        "crates/codeviz-rust/tests/fixtures/journeys",
        "crates/codeviz-python/tests/fixtures/journeys",
    ),
    "demo": ("demo/axum-server", "demo/fastapi-server"),
}
SIDES = ("rust", "python")


def plain(unit: str) -> str:
    """A function's name without what only one of the languages puts in it."""
    name = unit.split(":", 1)[1].replace("::", ".")
    name = re.sub(r"\{impl#[^}]*\}\.", "", name)
    name = name.replace("{closure#", "{lambda#").replace("{async#", "{lambda#")
    name = name.split(".", 1)[1] if "." in name else name
    # What makes a value, by its usual name in Rust; the root of a crate is a file here.
    return re.sub(r"\.__init__$", ".new", name).replace("main.main", "main")


def shape(steps: list, calls: dict) -> str:
    """What a body does, in order, leaving out calls that leave the project."""
    parts = []
    for step in steps:
        match step["step"]:
            case "call":
                call = calls[step["call"]]
                if not call["targets"]:
                    continue
                names = sorted(
                    plain(target["unit"])
                    + ("~" if target["certainty"] == "inferred" else "")
                    for target in call["targets"]
                )
                mode = call.get("mode", "call")
                parts.append(
                    ("" if mode == "call" else f"{mode} ")
                    + "|".join(names)
                    + ("?" if call.get("propagates") else "")
                )
            case "branch":
                arms = [shape(arm.get("body", []), calls) for arm in step["arms"]]
                if any(arms):
                    parts.append("{" + " / ".join(arm or "-" for arm in arms) + "}")
            case "loop":
                if body := shape(step.get("body", []), calls):
                    parts.append(f"[{body}]")
            case "exit":
                # An exception is an object, made by a call before it is raised.
                if step["kind"] == "error" and parts and parts[-1].endswith(".new"):
                    parts.pop()
                parts.append("!" + step["kind"])
            case other:
                parts.append(f"<{other}>")
    return " ".join(parts)


def summary(document: dict) -> dict[str, str]:
    """Every fact about a document that is compared, by what it is about."""
    facts = {}
    for unit in document["units"]:
        if unit.get("role") == "invocable":
            calls = {call["key"]: call for call in unit.get("calls", [])}
            facts[plain(unit["id"])] = shape(unit.get("body") or [], calls) or "-"
    for entry in document["entries"]:
        verb = entry["label"] if entry["kind"] == "http" else entry["kind"]
        facts[f"entry {verb}"] = plain(entry["unit"])
    return facts


def analyze(binary: Path, project: Path) -> dict:
    with tempfile.TemporaryDirectory() as folder:
        out = Path(folder) / "out.json"
        command = [binary, "analyze", project, "--resolve", "syntax", "-o", out]
        done = subprocess.run(command, capture_output=True, text=True, timeout=60)
        if done.returncode:
            sys.exit(f"{binary.name} failed on {project}:\n{done.stderr}")
        return json.loads(out.read_text(encoding="utf-8"))


def resolved(document: dict) -> str:
    calls = [call for unit in document["units"] for call in unit.get("calls", [])]
    reach = sum(bool(call["targets"]) for call in calls)
    return f"{reach} of {len(calls)} calls"


def drifted() -> Iterator[str]:
    """Files of the shared crates that are not what the original has."""

    def files(root: Path) -> dict[str, bytes]:
        return {
            path.relative_to(root).as_posix(): path.read_bytes().replace(b"\r\n", b"\n")
            for crate in SHARED
            for path in (root / "crates" / crate).rglob("*")
            if path.is_file()
        }

    theirs, ours = files(ORIGINAL), files(HERE)
    for name in sorted(theirs.keys() | ours.keys()):
        if theirs.get(name) != ours.get(name):
            yield name


def binary(root: Path, name: str) -> Path:
    suffix = ".exe" if os.name == "nt" else ""
    built = [root / "target" / kind / (name + suffix) for kind in ("release", "debug")]
    built = [path for path in built if path.exists()]
    if not built:
        sys.exit(f"{name} is not built: run `cargo build -p {name}` in {root}")
    return max(built, key=lambda path: path.stat().st_mtime)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--rust", type=Path, help="the original's codeviz")
    parser.add_argument("--python", type=Path, help="this project's codeviz-py")
    parser.add_argument("--write", action="store_true", help="print what is unlisted")
    args = parser.parse_args()
    tools = (
        args.rust or binary(ORIGINAL, "codeviz"),
        args.python or binary(HERE, "codeviz-py"),
    )
    listed = tomllib.loads((HERE / "tools/parity.toml").read_text(encoding="utf-8"))
    failed = False

    drift = list(drifted())
    print(f"shared crates: {len(drift)} files differ from the original's")
    for name in drift:
        failed = True
        print(f"  {name}")

    for case, projects in CASES.items():
        documents = [
            analyze(tool, root / project)
            for tool, root, project in zip(tools, (ORIGINAL, HERE), projects)
        ]
        rust, python = (summary(document) for document in documents)
        known = {item["about"]: item for item in listed.get(case, [])}
        same, explained, wrong = 0, 0, []
        for about in sorted(rust.keys() | python.keys()):
            pair = (rust.get(about, ""), python.get(about, ""))
            item = known.pop(about, None)
            if pair[0] == pair[1]:
                same += 1
                if item:
                    wrong.append(f"{about}: listed as different, but is the same")
            elif item and pair == tuple(item.get(side, "") for side in SIDES):
                explained += 1
            else:
                wrong.append(f"{about}\n      rust   {pair[0]}\n      python {pair[1]}")
                if args.write:
                    print(f"[[{case}]]\nabout = {json.dumps(about)}")
                    for side, value in zip(SIDES, pair):
                        if value:
                            print(f"{side} = {json.dumps(value)}")
                    print('why = ""\n')
        wrong += [f"{about}: listed, but in neither" for about in known]
        print(
            f"{case}: {same} the same, {explained} differ as explained, "
            f"{len(wrong)} unexplained  (rust {resolved(documents[0])}, "
            f"python {resolved(documents[1])})"
        )
        for line in wrong:
            failed = True
            print(f"  {line}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
