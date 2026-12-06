#!/usr/bin/env python3
"""Issue #106 regression scenarios on two builds: ABBA comparison, summaries and bisection.

  compare   build two checkouts' rust/tests/regression_scenarios.rs (the head's runner,
            adapted to an older API) and run them in ABBA order on one index;
  summarize compare two records files (for example a baseline and a later run);
  bisect    for `git bisect run`: build the current checkout, run one scenario and exit 0
            (good), 1 (bad: slower than the reference by --threshold, or other results)
            or 125 (cannot build: skip). Pass --runner with a checkout that has the runner
            when bisecting revisions that predate it;
  gate      apply per-class release budgets to search-matrix samples.

Timings are descriptive (p95 needs 20 samples, p99 100); only result digests are exact.
Open a copy of a real index (`cp -c` on APFS): the reader takes a lock file in it.
"""
import argparse
import contextlib
import importlib.util
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys

TOOL = Path(__file__).resolve().parent
_SPEC = importlib.util.spec_from_file_location("measure_indexing_responsiveness",
                                               TOOL / "measure_indexing_responsiveness.py")
MEASURE = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(MEASURE)

RUNNER = "rust/tests/regression_scenarios.rs"
MANIFEST = "rust/src/perf_manifest.rs"
SCENARIOS = "rust/tests/perf/regression_scenarios.json"
TEST = "measure_regression_scenarios"


@contextlib.contextmanager
def injected(checkout, head):
    """The head's runner (adapted to the checkout's API) and manifest module in `checkout`,
    restored afterwards so a bisection can move on."""
    files = {RUNNER: MEASURE.fixture_for_revision((head / RUNNER).read_text(), MEASURE.engine_sources(checkout),
                                                  MEASURE.engine_sources(head)),
             MANIFEST: (head / MANIFEST).read_text()}
    saved = {name: (checkout / name).read_bytes() if (checkout / name).exists() else None for name in files}
    try:
        for name, text in files.items():
            (checkout / name).write_text(text)
        yield
    finally:
        for name, content in saved.items():
            if content is None:
                (checkout / name).unlink(missing_ok=True)
            else:
                (checkout / name).write_bytes(content)


def build(checkout, head, label, out, env):
    with injected(checkout, head):
        return MEASURE.build(checkout, label, out, env, test="regression_scenarios")


def revision(checkout):
    return subprocess.check_output(["git", "-C", str(checkout), "rev-parse", "HEAD"], text=True).strip()


def run(binary, records, env):
    subprocess.run([str(binary), TEST, "--ignored", "--exact", "--nocapture", "--test-threads=1"],
                   check=True, env=env | {"OTZ_OUT": str(records)}, stdout=subprocess.DEVNULL)
    return read(records)


def read(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]


def summaries(records):
    return {r["scenario"]: r for r in records if r["kind"] == "summary"}


def answer(summary):
    return [summary.get(k) for k in ("digest", "identity_digest", "counts_digest", "total", "truncated")]


def p50(summary, variant):
    stat = summary["variants"].get(variant, {}).get("total_ms", {})
    return stat.get("p50")


def compare(runs):
    """runs: {label: [records of each repetition]}. Result changes, ratios and a table."""
    labels = list(runs)
    scenarios = list(summaries(runs[labels[0]][0]))
    changes, rows = [], []
    for scenario in scenarios:
        answers = {label: {json.dumps(answer(summaries(records)[scenario])) for records in runs[label]}
                   for label in labels}
        if len({frozenset(a) for a in answers.values()}) > 1:
            changes.append({"scenario": scenario} | {label: sorted(a) for label, a in answers.items()})
        row = {"scenario": scenario}
        for variant in ("cold", "warm", "cold_with_background"):
            medians = {label: [p50(summaries(records)[scenario], variant) for records in runs[label]]
                       for label in labels}
            if any(None in values for values in medians.values()):
                continue
            row[variant] = {label: statistics.median(values) for label, values in medians.items()}
            if len(labels) == 2 and len(medians[labels[0]]) == len(medians[labels[1]]):
                row[variant]["ratios"] = [b / a if a else None for a, b in zip(medians[labels[0]], medians[labels[1]])]
        rows.append(row)
    return changes, rows


def table(rows, labels):
    lines = [f"| scenario | variant | {labels[0]} p50 ms | {labels[-1]} p50 ms | ratio |", "|---|---|---:|---:|---:|"]
    for row in rows:
        for variant in ("cold", "warm", "cold_with_background"):
            if variant in row:
                a, b = row[variant][labels[0]], row[variant][labels[-1]]
                lines.append(f"| {row['scenario']} | {variant} | {a:.1f} | {b:.1f} | {b / a if a else float('nan'):.2f} |")
    return "\n".join(lines)


def scenario_env(args):
    env = os.environ.copy()
    for name, value in (("OTZ_INDEX", args.index), ("OTZ_LIBRARY_DB", args.library_db),
                        ("OTZ_LEXICAL_DB", args.lexical_db), ("OTZ_ONLY", args.only),
                        ("OTZ_RUNS", args.runs), ("OTZ_TYPING_RUNS", args.typing_runs)):
        if value is not None:
            env[name] = str(value)
    return env


def command_compare(args):
    args.base, args.head, args.out = (p.resolve() for p in (args.base, args.head, args.out))
    if args.base == args.head:
        sys.exit("base and head must be different checkouts")
    args.out.mkdir(parents=True, exist_ok=True)
    env = scenario_env(args) | {"OTZ_SCENARIOS": str(args.head / SCENARIOS)}
    binaries = {label: build(path, args.head, label, args.out, env)
                for label, path in (("base", args.base), ("head", args.head))}
    shas = {"base": revision(args.base), "head": revision(args.head)}
    runs = {"base": [], "head": []}
    for repeat in range(args.repeats):
        for label in (["base", "head"] if repeat % 2 == 0 else ["head", "base"]):
            records = args.out / f"{label}-{repeat}.jsonl"
            runs[label].append(run(binaries[label], records, env | {"OTZARIA_ENGINE_GIT_SHA": shas[label]}))
            print(f"{label} repeat {repeat}: {records}", flush=True)
    return report(runs, args.out, args.allow_result_change)


def report(runs, out, allow_result_change):
    changes, rows = compare(runs)
    labels = list(runs)
    (out / "comparison.json").write_text(json.dumps({"result_changes": changes, "scenarios": rows}, indent=2) + "\n")
    print(table(rows, labels))
    for change in changes:
        print(f"results changed: {json.dumps(change, ensure_ascii=False)}")
    return 1 if changes and not allow_result_change else 0


def command_summarize(args):
    runs = {Path(path).stem: [read(path)] for path in args.records}
    if len(runs) != 2:
        sys.exit("summarize takes two records files")
    args.out.mkdir(parents=True, exist_ok=True)
    return report(runs, args.out, args.allow_result_change)


def command_bisect(args):
    # git bisect reads any exit but 0, 1 and 125 as fatal and 1 as "bad": anything that is
    # not a measured verdict is a skip.
    try:
        return bisect_verdict(args)
    except Exception as error:  # noqa: BLE001
        print(f"skip: {type(error).__name__}: {error}", file=sys.stderr)
        return 125


def bisect_verdict(args):
    checkout = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
    head = (args.runner or checkout).resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    env = scenario_env(args) | {"OTZ_ONLY": args.scenario, "OTZ_SCENARIOS": str(head / SCENARIOS),
                                "OTZARIA_ENGINE_GIT_SHA": revision(checkout)}
    binary = build(checkout, head, "bisect", args.out, env)
    current = summaries(run(binary, args.out / f"{revision(checkout)}.jsonl", env))[args.scenario]
    reference = summaries(read(args.reference))[args.scenario]
    if answer(current) != answer(reference):
        print(f"results differ from the reference: {answer(current)} vs {answer(reference)}")
        return 1 if args.criterion in ("results", "both") else 0
    ratio = p50(current, args.variant) / p50(reference, args.variant)
    print(f"{args.scenario} {args.variant} p50 ratio to the reference: {ratio:.2f}")
    return 1 if args.criterion in ("time", "both") and ratio > args.threshold else 0


def command_gate(args):
    """Budgets: {class: {variant: {"p95_ms": limit}}}; a class without one is only reported."""
    budgets = json.loads(args.budgets.read_text()).get("budgets", {})
    if not budgets:
        print(f"::warning title=Release gate has no budgets::{args.budgets} sets none; every class is only "
              "reported. Set per-class p95 budgets from a baseline on the release machine.", flush=True)
    samples = {}
    for line in args.samples.read_text().splitlines():
        if "OTZARIA_SEARCH_SAMPLE " in line:
            record = json.loads(line.partition("OTZARIA_SEARCH_SAMPLE ")[2])
            samples.setdefault((record["class"], record["variant"]), []).extend(record["samples_ms"])
    # Walk required budgets too: a removed/skipped class is missing evidence, not a pass.
    required = {(cls, variant) for cls, variants in budgets.items() for variant, limits in variants.items()
                if limits.get("p95_ms") is not None}
    failures = 0
    if not samples:
        print("::error title=Missing search measurements::No search samples were recorded.")
        failures += 1
    for cls, variant in sorted(set(samples) | required):
        values = samples.get((cls, variant), [])
        limit = budgets.get(cls, {}).get(variant, {}).get("p95_ms")
        valid_number = lambda value: isinstance(value, (int, float)) and not isinstance(value, bool) \
            and math.isfinite(value) and value >= 0
        if limit is not None and not valid_number(limit):
            print(f"::error title=Invalid search budget::{cls}/{variant}: p95_ms must be finite and nonnegative.")
            failures += 1
            continue
        if not all(valid_number(value) for value in values):
            print(f"::error title=Invalid search measurements::{cls}/{variant}: samples must be finite and nonnegative.")
            failures += 1
            continue
        if not values:
            print(f"::error title=Missing search measurements::{cls}/{variant}: no samples for budget {limit}.")
            failures += 1
            continue
        stats = MEASURE.describe(values)
        verdict = "no budget" if limit is None else ("no p95 (too few samples)" if stats["p95"] is None
                                                     else "ok" if stats["p95"] <= limit else "OVER")
        failures += verdict in ("OVER", "no p95 (too few samples)") and limit is not None
        print(f"{cls:<20} {variant:<5} n={stats['n']:<4} p50={stats['median']:.2f} p95={stats['p95']} "
              f"budget={limit} {verdict}")
    return 1 if failures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)

    def scenario_options(sub):
        sub.add_argument("--index", type=Path, help="a copy of the index (OTZ_INDEX); default: synthetic")
        sub.add_argument("--library-db", type=Path)
        sub.add_argument("--lexical-db", type=Path)
        sub.add_argument("--only", help="scenario ids, comma-separated")
        sub.add_argument("--runs", type=int, help="cold and warm runs per scenario (20)")
        sub.add_argument("--typing-runs", type=int)
        sub.add_argument("--out", type=Path, required=True)
        sub.add_argument("--allow-result-change", action="store_true")

    sub = commands.add_parser("compare", help="ABBA runs of two checkouts")
    sub.add_argument("--base", type=Path, required=True)
    sub.add_argument("--head", type=Path, required=True)
    sub.add_argument("--repeats", type=int, default=2)
    scenario_options(sub)
    sub.set_defaults(handler=command_compare)

    sub = commands.add_parser("summarize", help="compare two records files")
    sub.add_argument("records", nargs="+")
    sub.add_argument("--out", type=Path, required=True)
    sub.add_argument("--allow-result-change", action="store_true")
    sub.set_defaults(handler=command_summarize)

    sub = commands.add_parser("bisect", help="for git bisect run")
    sub.add_argument("--reference", type=Path, required=True, help="records of a good revision")
    sub.add_argument("--scenario", required=True)
    sub.add_argument("--variant", default="cold")
    sub.add_argument("--threshold", type=float, default=1.25)
    sub.add_argument("--criterion", choices=("time", "results", "both"), default="time")
    sub.add_argument("--runner", type=Path, help="checkout whose runner to inject (default: the current one)")
    scenario_options(sub)
    sub.set_defaults(handler=command_bisect)

    sub = commands.add_parser("gate", help="apply release budgets to search-matrix samples")
    sub.add_argument("--samples", type=Path, required=True)
    sub.add_argument("--budgets", type=Path, required=True)
    sub.set_defaults(handler=command_gate)

    args = parser.parse_args()
    sys.exit(args.handler(args))


if __name__ == "__main__":
    main()
