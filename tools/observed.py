#!/usr/bin/env python3
"""Check a document against calls that really happened.

    python tools/observed.py DOCUMENT ROOT -m MODULE [ARGS...]

Runs a module of the analyzed project (its sources under ROOT) with a profiler on, and
looks up every call one of the project's functions made to another in the document. A
call the document lacks is one the analyzer missed: no type checker is asked.

Only calls written as calls (or as `with` or a property) are looked up: what an operator,
a loop or an attribute hook runs is not in a document by design.
"""

import dis
import json
import runpy
import sys
from collections import Counter
from pathlib import Path

WRITTEN = ("CALL", "BEFORE_WITH", "LOAD_SPECIAL", "LOAD_ATTR", "STORE_ATTR", "INSTRUMENTED_CALL")


def main() -> None:
    document = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    root = Path(sys.argv[2]).resolve()
    module, sys.argv = sys.argv[4], [sys.argv[4], *sys.argv[5:]]

    # A function by where it is: its file and any line of its `def`.
    spans: dict[str, list] = {}
    for unit in document["units"]:
        at = unit.get("location") or {}
        if unit["role"] == "invocable" and "range" in at:
            lines = at["range"]
            spans.setdefault(at["uri"], []).append(
                (lines["start_line"], lines["end_line"], unit)
            )
    edges = {
        unit["id"]: {t["unit"] for call in unit.get("calls", []) for t in call["targets"]}
        for unit in document["units"]
    }

    prefix = str(root) + ("\\" if sys.platform == "win32" else "/")
    found: dict = {}

    def unit_of(code) -> str | None:
        if code not in found:
            found[code] = None
            if code.co_filename.startswith(prefix) and code.co_name[0] != "<":
                uri = code.co_filename[len(prefix) :].replace("\\", "/")
                inside = [s for s in spans.get(uri, []) if s[0] <= code.co_firstlineno <= s[1]]
                named = [s for s in inside if s[2]["name"] == code.co_name]
                if best := max(named, key=lambda s: s[0], default=None):
                    found[code] = best[2]["id"]
        return found[code]

    seen: Counter = Counter()

    def watch(frame, event, _) -> None:
        if event != "call" or not (caller := frame.f_back):
            return
        callee, outer = unit_of(frame.f_code), unit_of(caller.f_code)
        if callee and outer:
            seen[outer, callee, caller.f_code, caller.f_lasti, frame.f_code.co_flags & 0x2A0] += 1

    sys.path.insert(0, str(root))
    sys.setprofile(watch)
    try:
        runpy.run_module(module, run_name="__main__", alter_sys=True)
    except SystemExit:
        pass
    finally:
        sys.setprofile(None)

    opcodes: dict = {}
    hit, missed, unwritten = set(), {}, set()
    for outer, callee, code, at, _ in seen:
        if code not in opcodes:
            opcodes[code] = {i.offset: i.opname for i in dis.get_instructions(code)}
        edge = (outer, callee)
        if callee in edges[outer]:
            hit.add(edge)
        elif not opcodes[code].get(at, "").startswith(WRITTEN):
            unwritten.add(edge)
        else:
            line = next((p for _, _, p in code.co_lines() if p), code.co_firstlineno)
            for start, end, number in code.co_lines():
                if start <= at < end and number:
                    line = number
            missed[edge] = f"{code.co_filename[len(prefix):]}:{line}"
    missed = {edge: at for edge, at in missed.items() if edge not in hit}
    print(
        f"{len(hit) + len(missed)} calls between functions seen: {len(hit)} in the document, "
        f"{len(missed)} missing; {len(unwritten - hit)} not written as calls",
        file=sys.stderr,
    )
    for (outer, callee), at in sorted(missed.items(), key=lambda item: item[1]):
        print(f"  {at}  {outer} -> {callee}", file=sys.stderr)


if __name__ == "__main__":
    main()
