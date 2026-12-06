#!/usr/bin/env python3
"""Compare the same opt-in public-API fixture on two checked-out revisions."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys


# A call in a fixture passes each optional argument a base may predate as `None` on its own
# line with this comment; a base without that parameter gets the same call without the line.
# `<name>` is the parameter; the two older spellings name bold_only and line_ranges.
_MARKER = re.compile(r"^None, // measurement adapter: optional (\w[\w -]*)$")
_LEGACY_MARKERS = {"bold-only scope": "bold_only", "line-range scope": "line_ranges"}
_BOLD_ARGUMENT = "                None, // measurement adapter: optional bold-only scope\n"
_RANGE_ARGUMENT = "                None, // measurement adapter: optional line-range scope\n"


class AdapterUnsupported(ValueError):
    """The base API differs beyond marked optional arguments: no like-for-like comparison."""


def engine_sources(root):
    """Every Rust source of the crate, so a method that moved to another file is still found."""
    return "\n".join(path.read_text() for path in sorted((Path(root) / "rust/src").rglob("*.rs")))


def _closing(text, start, opening, closing):
    depth = 0
    for index in range(start, len(text)):
        if text[index] == opening:
            depth += 1
        elif text[index] == closing:
            depth -= 1
            if depth == 0:
                return index
    return -1


def _split(params):
    """Top-level comma-separated parameters as (name, type with whitespace removed)."""
    parts, depth, current = [], 0, ""
    for char in params.replace("->", "\u2192"):
        depth += (char in "<([") - (char in ">)]")
        if char == "," and depth == 0:
            parts.append(current)
            current = ""
        else:
            current += char
    parts.append(current)
    result = []
    for part in (re.sub(r"\s+", "", part) for part in parts):
        if part:
            name, _, kind = part.partition(":")
            result.append((name.removeprefix("mut"), kind))
    return result


def methods(source, name):
    """The parameters after `self` of every `pub fn name(&self, ...)`, generics allowed."""
    found = []
    for match in re.finditer(rf"\bpub fn {name}\b\s*", source):
        at = match.end()
        if source.startswith("<", at):
            at = _closing(source.replace("->", "\u2192\u2192"), at, "<", ">") + 1
            at += len(source[at:]) - len(source[at:].lstrip())
        if not source.startswith("(", at):
            continue
        params = _split(source[at + 1:_closing(source, at, "(", ")")])
        if params and params[0][0] in ("&self", "&mutself", "self"):
            found.append(params[1:])
    return found


def marked_calls(fixture):
    """Each call carrying marked arguments: (function name, {parameter: line index})."""
    lines = fixture.splitlines(keepends=True)
    calls = {}
    for index, line in enumerate(lines):
        marker = _MARKER.match(line.strip())
        if marker is None:
            continue
        parameter = _LEGACY_MARKERS.get(marker[1], marker[1])
        depth = 0
        for opener in range(index - 1, -1, -1):
            depth += lines[opener].count(")") - lines[opener].count("(")
            if depth < 0:
                break
        else:
            raise ValueError("cannot identify the measurement call of a marked argument")
        name = re.search(r"(\w+)\($", lines[opener].rstrip())
        if name is None:
            raise ValueError("cannot identify the measurement call of a marked argument")
        name, marked = calls.setdefault(opener, (name[1], {}))
        if parameter in marked:
            raise ValueError(f"cannot identify the measurement call: {name} repeats a marked argument")
        marked[parameter] = index
    return list(calls.values())


def fixture_for_revision(fixture, engine_source, head_source):
    """The same workload for a base whose methods may predate marked optional arguments.
    Head problems are errors; a base that differs otherwise raises AdapterUnsupported."""
    lines = fixture.splitlines(keepends=True)
    calls = marked_calls(fixture)
    if not calls:
        raise ValueError("cannot identify the exact-search measurement call")
    dropped = set()
    for name, marked in calls:
        optional = lambda params: all(any(n == p and t.startswith("Option<") for n, t in params) for p in marked)
        head = next((params for params in methods(head_source, name) if optional(params)), None)
        if head is None:
            raise ValueError(f"cannot identify the measurement call: no `pub fn {name}(&self, ...)` "
                             f"with optional {', '.join(sorted(marked))} in the head")
        for base in methods(engine_source, name):
            names = {n for n, _ in base}
            missing = [n for n, _ in head if n in marked and n not in names]
            if [t for n, t in head if n not in missing] == [t for _, t in base]:
                dropped.update(marked[n] for n in missing)
                break
        else:
            raise AdapterUnsupported(
                f"{name}: the base signature differs from the head's beyond its marked optional "
                f"arguments ({', '.join(sorted(marked))}). Mark a new optional argument as "
                f"`None, // measurement adapter: optional <name>` on its own line; "
                f"otherwise base and head are not compared like for like.")
    return "".join(line for index, line in enumerate(lines) if index not in dropped)


def build(root, label, output, env, test="indexing_throughput"):
    # One target directory for both revisions, so their shared dependencies
    # build once; each binary is copied out before the next build.
    target = env.get("CARGO_TARGET_DIR") or str(output / "target")
    completed = subprocess.run(
        ["cargo", "test", "--manifest-path", str(root / "rust/Cargo.toml"),
         "--locked", "--release", "--test", test, "--no-run",
         "--message-format=json"],
        check=False, text=True, stdout=subprocess.PIPE, env=env | {"CARGO_TARGET_DIR": target},
    )
    if completed.returncode:
        # Cargo's detailed diagnostics are in JSON stdout, not stderr. Surface
        # them before raising instead of leaving CI with only an exit status.
        for line in completed.stdout.splitlines():
            message = json.loads(line)
            if message.get("reason") == "compiler-message":
                rendered = message["message"].get("rendered")
                if rendered:
                    print(rendered, end="", file=sys.stderr)
        completed.check_returncode()
    executables = []
    for line in completed.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message.get("executable"):
            if message["target"]["name"] == test:
                executables.append(message["executable"])
    if len(executables) != 1:
        raise RuntimeError(f"expected one benchmark executable, found {executables}")
    binary = output / label
    shutil.copy2(executables[0], binary)
    return binary


def binary_sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as binary:
        for chunk in iter(lambda: binary.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


# A paired head/base median ratio above this in every repetition is annotated, never failed:
# shared CI runners are too noisy for a timing gate.
WARNING_RATIO = 1.25


def core_cases(cpus):
    """Two, four and eight cores where the runner has more, all of them, and two in economy."""
    cases = [("two-core-normal", cpus[:2], False)]
    cases += [(f"{name}-core-normal", cpus[:n], False) for n, name in ((4, "four"), (8, "eight")) if len(cpus) > n]
    cases += [("available-cores-normal", cpus, False), ("two-core-economy", cpus[:2], True)]
    return cases


def machine():
    """CPU model and memory, the machine half of the run manifest (issue #106 · 01)."""
    model = None
    try:
        model = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                      if line.startswith("model name")), None)
    except OSError:
        pass
    memory = None
    try:
        memory = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
    except (ValueError, OSError, AttributeError):
        pass
    return {"cpu_model": model, "cpu_count": os.cpu_count(), "memory_total_bytes": memory}


def run_test(binary, test, affinity, env, timeout):
    command = [str(binary), test, "--ignored", "--exact", "--nocapture", "--test-threads=1"]
    if affinity is not None:
        command = ["taskset", "-c", ",".join(map(str, affinity))] + command
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, env=env, timeout=timeout).stdout


def tagged(stdout, tag):
    return [json.loads(line.partition(tag + " ")[2]) for line in stdout.splitlines() if tag + " " in line]


def compare_matrix(records):
    """Digest differences (failures) and timing warnings of the search matrix records."""
    changes, warnings, summary = [], [], []
    keys = sorted({(r["class"], r["variant"]) for r in records})
    for key in keys:
        selected = [r for r in records if (r["class"], r["variant"]) == key]
        answers = {label: sorted({(r["digest"], r["hits"], r["total"], r["truncated"]) for r in selected
                                  if r["revision"] == label}) for label in ("before", "after")}
        if answers["before"] != answers["after"]:
            changes.append({"class": key[0], "variant": key[1]} | answers)
        ratios = []
        for repeat in sorted({r["repeat"] for r in selected}):
            medians = {r["revision"]: statistics.median(r["samples_ms"]) for r in selected if r["repeat"] == repeat}
            if medians.get("before") and "after" in medians:
                ratios.append(medians["after"] / medians["before"])
        if ratios and all(ratio > WARNING_RATIO for ratio in ratios):
            warnings.append(f"search matrix {key[0]}/{key[1]}: head/base median ratio "
                            + ", ".join(f"{ratio:.2f}" for ratio in ratios))
        summary.append({"class": key[0], "variant": key[1], "ratios": ratios} | {
            label: describe([v for r in selected if r["revision"] == label for v in r["samples_ms"]])
            for label in ("before", "after")})
    return changes, warnings, summary


def describe(values):
    values = sorted(v for v in values if v is not None)
    n = len(values)
    rank = lambda p, minimum: values[max(1, math.ceil(n * p)) - 1] if n >= minimum else None
    return {"n": n, "min": values[0] if n else None, "median": statistics.median(values) if n else None,
            "p95": rank(0.95, 20), "p99": rank(0.99, 100), "max": values[-1] if n else None}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--head", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--allow-result-change", action="store_true",
                        help="report, instead of failing on, search results that differ between base and head")
    args = parser.parse_args()
    if args.repeats < 2:
        parser.error("at least two repetitions are required")
    args.base, args.head, args.out = (p.resolve() for p in (args.base, args.head, args.out))
    if args.base == args.head:
        parser.error("base and head must be different checkouts")
    args.out.mkdir(parents=True, exist_ok=True)
    fixture = (args.head / "rust/tests/indexing_throughput.rs").read_text()
    head_source = engine_sources(args.head)
    # Assert the head is the known current API, then make the sole compatibility
    # adaptation in the copied baseline fixture. No data/query/flags change.
    if fixture_for_revision(fixture, head_source, head_source) != fixture:
        raise ValueError("head fixture does not match its search signatures")
    try:
        baseline_fixture = fixture_for_revision(fixture, engine_sources(args.base), head_source)
    except AdapterUnsupported as error:
        # Not the pull request's fault, and nothing to compare: say so and pass.
        (args.out / "adapter-unsupported.txt").write_text(f"{error}\n")
        print(f"::warning title=Measurement adapter unsupported::{error} Base/head comparison skipped.", flush=True)
        return
    (args.base / "rust/tests/indexing_throughput.rs").write_text(baseline_fixture)
    cpus = sorted(os.sched_getaffinity(0))
    environment = os.environ | {"OTZARIA_BENCH_LINES": "12000"}
    environment.pop("OTZARIA_BENCH_ECONOMY", None)
    binaries = {label: build(path, label, args.out, environment)
                for label, path in [("before", args.base), ("after", args.head)]}
    metadata = {
        "platform": platform.platform(), "affinity": cpus, "machine": machine(),
        "base": subprocess.check_output(["git", "-C", str(args.base), "rev-parse", "HEAD"], text=True).strip(),
        "head": subprocess.check_output(["git", "-C", str(args.head), "rev-parse", "HEAD"], text=True).strip(),
        "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
        "profile": "release", "features": "default",
        "fixture_lines_per_book": int(environment["OTZARIA_BENCH_LINES"]),
        "binary_sha256": {label: binary_sha256(binary) for label, binary in binaries.items()},
        "notes": ["Synthetic, local SQLite fixture; not a full library or slow-storage experiment.",
                  "Indexing cases: repeated exact search with warm caches, not cold-query latency.",
                  "Search matrix: fixed query classes, query-cold (caches released) and warm; result digests must match base.",
                  "CPU affinity is a constrained-core scenario, not a different CPU or RAM device.",
                  "No Flutter UI frames are measured; no timing fails this job, a paired slowdown only warns.",
                  "Baseline and head run the same fixture and default search scope; only optional API arguments are adapted on older bases.",
                  "Additional diagnostic counters only exist on the head."],
    }
    (args.out / "environment.json").write_text(json.dumps(metadata, indent=2) + "\n")
    cases = core_cases(cpus)
    records = []
    matrix = []
    with (args.out / "samples.jsonl").open("w") as samples:
        for case, affinity, economy in cases:
            expected_stamps = None
            for repeat in range(args.repeats):
                for label in (["before", "after"] if repeat % 2 == 0 else ["after", "before"]):
                    env = environment.copy()
                    if economy:
                        env["OTZARIA_BENCH_ECONOMY"] = "1"
                    stdout = run_test(binaries[label], "measure_search_during_indexing", affinity, env, 180)
                    lines = tagged(stdout, "OTZARIA_RESPONSIVENESS")
                    if len(lines) != 1:
                        raise RuntimeError(f"expected one JSON sample: {stdout}")
                    result = lines[0] | {"case": case, "revision": label, "repeat": repeat, "affinity": affinity}
                    diagnostic_fields = ("active_preparations", "peak_active_preparations", "reserved_bytes", "peak_reserved_bytes")
                    for key in diagnostic_fields:
                        match = re.search(rf"\b{key}: (\d+)", result["diagnostics"])
                        result[key] = int(match[1]) if match else None
                    if label == "after" and any(result[key] is None for key in diagnostic_fields):
                        raise RuntimeError("head binary is missing indexing diagnostics; refusing a stale-build comparison")
                    if result["search_samples"] == 0:
                        raise RuntimeError("no search overlapped indexing")
                    if expected_stamps is None:
                        expected_stamps = result["stamps"]
                    elif result["stamps"] != expected_stamps:
                        raise RuntimeError(f"document fingerprints changed in {case}/{label}")
                    records.append(result)
                    samples.write(json.dumps(result) + "\n")
                    samples.flush()
                    print(json.dumps({key: value for key, value in result.items() if key != "stamps"}), flush=True)
        for repeat in range(args.repeats):
            for label in (["before", "after"] if repeat % 2 == 0 else ["after", "before"]):
                stdout = run_test(binaries[label], "measure_search_matrix", None, environment, 300)
                for result in tagged(stdout, "OTZARIA_SEARCH_SAMPLE"):
                    result |= {"revision": label, "repeat": repeat}
                    matrix.append(result)
                    samples.write(json.dumps(result | {"kind": "search_matrix"}) + "\n")
    medians = []
    metrics = ["search_during_p50_ms", "search_during_p95_ms", "search_during_p99_ms", "docs_per_sec",
               "add_ms", "commit_ms", "first_search_after_commit_ms", "cpu_seconds", "add_cpu_seconds",
               "commit_cpu_seconds", "peak_rss_kib", "peak_buffered_bytes", "spilled_bytes",
               "peak_active_preparations", "peak_reserved_bytes"]
    warnings = []
    for case, _, _ in cases:
        for label in binaries:
            selected = [r for r in records if r["case"] == case and r["revision"] == label]
            medians.append({"case": case, "revision": label, "n": len(selected)} | {
                key: statistics.median(r[key] for r in selected) if all(r.get(key) is not None for r in selected) else None
                for key in metrics
            })
        paired = [(a, b) for a in records for b in records if a["case"] == b["case"] == case
                  and a["repeat"] == b["repeat"] and a["revision"] == "after" and b["revision"] == "before"]
        if paired and all(a["search_during_p50_ms"] > WARNING_RATIO * b["search_during_p50_ms"] for a, b in paired):
            warnings.append(f"{case}: search during indexing p50 slower on head in every repetition")
        if paired and all(a["docs_per_sec"] * WARNING_RATIO < b["docs_per_sec"] for a, b in paired):
            warnings.append(f"{case}: indexing docs/s lower on head in every repetition")
    (args.out / "medians.json").write_text(json.dumps(medians, indent=2) + "\n")
    changes, matrix_warnings, summary = compare_matrix(matrix)
    warnings += matrix_warnings
    (args.out / "search-matrix.json").write_text(json.dumps(
        {"result_changes": changes, "warnings": warnings, "classes": summary}, indent=2) + "\n")
    for warning in warnings:
        print(f"::warning title=Performance (report only)::{warning}", flush=True)
    if changes:
        for change in changes:
            print(f"::{'warning' if args.allow_result_change else 'error'} title=Search results changed::"
                  f"{change['class']}/{change['variant']}: base {change['before']} head {change['after']}", flush=True)
        if not args.allow_result_change:
            sys.exit("search results differ between base and head; pass --allow-result-change for an intended change")


if __name__ == "__main__":
    main()
