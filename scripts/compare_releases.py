"""Rotate two CLI builds on the same local demos. Requires Python 3.11+."""
import argparse
import hashlib
import json
from pathlib import Path
import re
from statistics import median
import subprocess
from time import perf_counter


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["baseline", "candidate", "match", "clips", "output"]:
        parser.add_argument(name, type=Path)
    parser.add_argument("--round", type=int, required=True, help="First of three consecutive live rounds")
    parser.add_argument("--old-round", type=int, help="First round under the old ordinal numbering")
    parser.add_argument("--same-target", action="store_true", help="Compare two 2.x builds and require identical demo bytes")
    parser.add_argument("--threads", type=int, default=16)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    count = sum(1 for p in args.clips.iterdir() if p.is_file() and p.suffix.lower() == ".dem")
    if not count or args.runs < 1 or args.threads < 1:
        parser.error("provide a nonempty demo folder and positive run and thread counts")
    if args.output.resolve().is_relative_to(args.clips.resolve()):
        parser.error("keep benchmark output outside the clip input directory")
    args.output.mkdir(parents=True)
    engines = {"old14155": args.baseline, "new": args.candidate, "old14201": args.baseline}
    if args.same_target:
        engines = {"base": args.baseline, "new": args.candidate}
    for name, exe in engines.items():
        print(name, digest(exe), flush=True)
    for case in ["full-verified", "batch-verified", "trim", "many", "combined", "full"]:
        convert = case.startswith(("full", "batch"))
        names = list(engines) if convert or args.same_target else ["old14201", "new"]
        timings = {name: [] for name in names}
        reference = None
        for trial in range(args.runs if convert else args.runs + 2):
            offset = trial % len(names)
            for name in names[offset:] + names[:offset]:
                dest = args.output / case / name
                dest.mkdir(parents=True, exist_ok=True)
                if convert:
                    batch = case.startswith("batch")
                    source = args.clips if batch else args.match
                    output = dest / ("clips" if batch else "full.dem")
                    cmd = [source, "-o", output, "--threads", str(args.threads), "--json", "--force"]
                    if name.startswith("old"):
                        cmd.extend(["--target", name[3:]])
                    if case.endswith("-verified"):
                        cmd.append("--verify")
                else:
                    first = args.round if args.same_target or name == "new" else args.old_round or args.round
                    cmd = ["trim", args.match, "--force"]
                    if case == "many":
                        rounds = ",".join(str(first + i) for i in range(3))
                        cmd.extend(["--round-list", rounds, "--output-directory", dest])
                    else:
                        cmd.extend(["--round", str(first), "-o", dest / "clip.dem"])
                    if case == "combined":
                        cmd.append("--upgrade")
                start = perf_counter()
                run = subprocess.run([engines[name], *cmd], capture_output=True, stdin=subprocess.DEVNULL)
                seconds = perf_counter() - start
                (dest / "last.log").write_bytes(run.stdout + run.stderr)
                run.check_returncode()
                if convert:
                    rows = [json.loads(line) for line in run.stdout.splitlines()]
                    done = [row for row in rows if row["event"] == "done"]
                    if len(done) != (count if batch else 1):
                        raise ValueError(f"Incomplete conversion in {dest}")
                else:
                    ticks = sorted(re.findall(rb"logical ticks\s+(\d+) \.\. (\d+)", run.stdout))
                    if len(ticks) != (3 if case == "many" else 1):
                        raise ValueError(f"Missing tick range in {dest}")
                    if reference is None:
                        reference = ticks
                    if ticks != reference:
                        raise ValueError("Different tick windows. Check --old-round.")
                timings[name].append(seconds)
                row = dict(kind=case, engine=name, iteration=trial, seconds=seconds)
                with (args.output / "data.jsonl").open("a", encoding="utf8") as stream:
                    print(json.dumps(row), file=stream)
                print(case, name, trial, round(seconds, 4), flush=True)
        if args.same_target:
            def outputs(name):
                root = args.output / case / name
                return {p.relative_to(root): digest(p) for p in root.rglob("*.dem")}

            expected = count if case == "batch-verified" else 3 if case == "many" else 1
            baseline = outputs("base")
            if len(baseline) != expected or baseline != outputs("new"):
                raise ValueError(f"Different or missing demo bytes for {case}")
        elif case in ("trim", "many"):
            hashes = [[digest(p) for p in sorted((args.output / case / n).glob("*.dem"))] for n in names]
            if sorted(hashes[0]) != sorted(hashes[1]) or len(hashes[0]) != (3 if case == "many" else 1):
                raise ValueError(f"Different raw trim bytes for {case}")
        print("medians", case, {n: round(median(ts), 4) for n, ts in timings.items()}, flush=True)


if __name__ == "__main__":
    main()
