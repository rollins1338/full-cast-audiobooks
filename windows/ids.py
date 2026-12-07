#!/usr/bin/env python3
"""Print the chunk ids this plan produces, chapter by chapter, as JSON.

    python ids.py C:\\fullcast\\books\\<book>\\plan_win.json [--max-chars N]

dual_render.py runs this on the Windows PC and compares the result with the ids
it computes itself. Identical ids mean a chapter rendered here lands in the same
chunk cache there, so neither machine repeats or wastes the other's work.
"""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import render_engine


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv:
        print("usage: ids.py PLAN [--max-chars N]", file=sys.stderr)
        return 2
    plan_path = argv[0]
    max_chars = 200
    rest = argv[1:]
    for i, arg in enumerate(rest):
        if arg == "--max-chars" and i + 1 < len(rest):
            max_chars = int(rest[i + 1])
        elif arg.startswith("--max-chars="):
            max_chars = int(arg.split("=", 1)[1])
    plan, jobs, *_ = render_engine.load_plan(plan_path, {}, max_chars, None)
    render_engine.assign_ids(jobs)
    out = {}
    for job in jobs:
        out.setdefault(str(job["chapter"]), []).append(job["id"])
    json.dump(out, sys.stdout)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
