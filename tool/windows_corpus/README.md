# Issue 2996: bounded Windows Release engine measurements

This harness reproduces the standalone lexical-engine measurement for
[Otzaria/otzaria#2996](https://github.com/Otzaria/otzaria/issues/2996). The manual
`Windows Release corpus benchmark` workflow checks out its own harness revision
and the historical engine source separately. Ordinary Rust/Semantic, format and
native-assets CI remain unchanged. Benchmark completion is not an ordinary CI
matrix result.

## Run and inspect

Use `.github/workflows/windows-corpus-benchmark.yml` after that workflow is
available on the repository's default branch. Explicitly choose `measurements`
for the bounded pilot and five paired rounds, or the default `diagnostic-only`
for two short Windows process controls. For example:

```sh
gh workflow run windows-corpus-benchmark.yml --ref refactor -f mode=measurements
```

The workflow checks out engine commit
`ee0555d14522fdf836cfd0aed52368aea6f6955c` into `measurement-source/`. It executes
the harness from the workflow checkout, keeps outputs in `measurement-output/`,
and records the harness head, engine checkout head and manual workflow hash
separately. The engine checkout must match the fixed commit and all 395 source
hashes. Do not update those pins merely to make a newer engine pass the guard:
a new engine revision is a separate experiment requiring a source review.

The uploaded artifact contains `manifest.json`, raw phase records/logs, process
receipts, resource observations, an inventory of SHA-256 hashes, and
`summary.json` only after all five rounds complete. An incomplete manifest and
the underlying failure remain evidence, not a successful benchmark. The results
and historical run bindings are documented in
[`docs/benchmarks/windows-corpus-2996`](../../docs/benchmarks/windows-corpus-2996/README.md).

The cheap `Windows corpus harness controls` workflow runs 22 standard-library
tests on Ubuntu/Python 3.12 whenever this harness or either corpus workflow
changes. Run the same controls locally with:

```sh
python -B -m unittest discover -s tool/windows_corpus -p 'test_*.py' -v
```

These portable controls do not replace actual Windows Job/process controls or
constitute a corpus measurement.

## Source and data

The separate engine checkout remains byte-identical to
`ee0555d14522fdf836cfd0aed52368aea6f6955c`. `source-pins.json` checks its original
files before and after every child command. The existing ignored `measure_corpus` Rust
test is built once with Rust 1.99.0 for Windows MSVC, `--locked --release
--no-default-features --features sqlite-bundled --lib`; compilation is outside all
measurement windows. This is the standalone lexical engine, without the Flutter
bridge, the app's SQLite host, or an ONNX model.

The official public `v41-20261126162443` database is downloaded from two pinned
release assets. Size, each SHA-256, combined compressed SHA-256, zstd decoding,
SQLite header, output size and exact selection metadata are checked. The
unchanged fixture selects 225 books with 777,054 metadata lines, including the
five largest books. It reindexes the four largest (536,165 metadata lines) for
stress. Actual indexed document counts are reported separately. The corpus is
read-only, and its decompressed hash is checked again at the end. No installed
library, real user profile, lexical dictionary or private corpus is used.

## Pilot, order, and bounds

The controller has 5,400 seconds including 120 reserved for cleanup, within a
95-minute Windows 2022 job. Setup/toolchain is capped at 600 seconds, data
transfer at 600, decompression at 180, Release compilation at 1,200, initial
index build at 300, warmup at 90, and each pilot/measured phase at 180. Initial
free disk must be at least 16 GiB; ongoing floors are 3 GiB free disk and 2 GiB
available physical memory. No automatic retry, corpus expansion, or cap increase
is performed. A failed or incomplete phase remains raw evidence without credit.

After an uncounted warmup, a pilot runs baseline search plus index-only and mixed
normal/economy phases. It must complete naturally, preserve results/snapshot,
provide genuine preparation-start witnesses and all four mixed cases, and fit a
conservative 1.5-times pilot-based estimate of five measured rounds within the
remaining budget. Five rounds then use mode order NE, EN, NE, EN, NE. Each round
has a baseline search and both index-only/mixed scenarios in both modes. The odd
number leaves a one-position order imbalance, while each mode has exactly five
runs per scenario. Everything runs on the same host, binary, and prepared index.

Each baseline has 21 samples for each of the stock 16 query/order/group/offset
cases. The first sample per case is labelled `first_in_process`, never "cold":
the stock engine does not clear page caches between cases, and OS caches are not
evicted. Mixed search uses only the stock four cases (שבת/אמר × catalogue/relevance).
Warmup and pilot are retained but excluded from measured results.

## Proving the overlap window

A live indexing thread alone does not show that work has begun. Before each
stage there must be no `.otzaria-prepare-*` file in the private index. The monitor
then requires a nonzero such file, which existing `TextBuffer`/`DocumentSpool`
code creates during actual book preparation. After observing it, the monitor
counts complete stream JSONL records and excludes those records plus the next
possibly in-flight record. It also excludes the final stream, because indexing
can finish during that search. Accepted samples therefore start after observed
preparation and end before a later `!indexing.is_finished()` check. This proves a
bounded preparation/indexing-call interval, not uninterrupted simultaneous CPU
execution. If the witness or four-case sample inventory is absent, the phase is
inconclusive and execution stops; thread lifetime does not silently become PASS.

The stock mixed `index.total_ms` spans the search loop and join, including the
possibly overhanging final search. It is labelled **mixed phase elapsed**, not
the exact indexing work duration. Index-only elapsed time is reported separately.

## Metrics and limits

Raw `first_ms` is time to the engine's first nonempty stream callback; `total_ms`
is complete stream time. Neither is Flutter first paint. Fingerprints, total
counts, actual hits, grouping, and index snapshots must stay consistent across
modes and rounds. Each raw sample is retained, including the excluded boundaries.
Descriptive nearest-rank p95 requires at least 20 samples and p99 at least 100;
smaller cells report their count/min/mean/median/max without an invented tail
estimate. No latency SLO or historical-code speedup is claimed.

A Windows Job Object owns each process before its suspended main thread is
resumed. Descendants cannot escape through a creation race. Process handles and
job membership bind 100 ms samples to PID, creation FILETIME and executable image
path from the same process handle. The exact root must match the built executable;
all sampled members remain in the whole-Job sum. Stable image identity and natural
root/Job completion are required; no helper-name allowlist or child exclusion is
used. The output separates root-only working set/private bytes from sums over the
whole sampled Job, plus explicitly named OS high-water observations. Summed working
sets may count shared resident pages more than once; short-lived members or peaks
can fall between samples. Preparation buffer/spill/lock/read diagnostics remain
separate: their budget is not a process-RSS limit. Neither resource scope is total
Flutter-app RSS. OS/index caches remain warm; each measurement uses a fresh process.
Resource observations and process-owned cleanup are retained on failure.

If `QueryFullProcessImageNameW` fails after Job membership and process-handle
checks, the sampler preserves the original Windows error, traceback and creation
identity. It requests at most 50 ms of waiting on that same handle, clipped to
the remaining stage/controller budget. Only a positive process-exit result
before the deadline admits an explicit missing image/resource observation.
A process that remains live, a failed wait or incomplete identity still aborts.
The requested wait duration and observed wall time are distinct; scheduler delay
can make the latter longer. Missing memory stays null, never zero, and the
observed gap count is not a count of every possible unsampled short-lived process.

The optional diagnostic runs two synchronized real Windows children with a
test-only error injection after a successful real image query. One is released
and must exit naturally; the other stays live and must be rejected before owned
cleanup. Their Job membership, retained handles, process times and waits are
real, but the injected image-query error is not generated by the OS. This
diagnostic is capped at 120 seconds including 30 seconds for cleanup, with no
Rust build or corpus work. It provides mechanism evidence, not benchmark credit.

Before SDK setup, actual Windows controls exercise a sampled natural root, a
timed-out parent with children, a successful parent that leaves a live child, and
a parent with a sampled child that finishes naturally. Both natural controls
exercise the same identity and root/whole-Job admission as the measured phases.
The live-child
control covers an explicit build-only teardown policy: after a natural root exit
of zero and Cargo's successful executable report, still-owned build descendants
may be terminated through that same private Job. Their PID/creation identities,
termination and empty-Job proof are retained. This does not identify them as
compiler daemons or count setup as measurement. The executable is checked after
cleanup. Every measured phase still requires natural completion without forced
termination; the result parser is unchanged. Seven additional resource-admission
controls preserve separate root/Job totals and reject unowned samples, missing/drifting images, wrong root identity, forced or
failed completion, missing roots and duplicate/invalid memory observations.

Only small manifests, raw sample/log files, summaries and SHA inventories are
uploaded. Corpus files, indexes, build caches and models are excluded. The
existing Flutter snapshot/cancellation tests and full app Release/first-paint
scope are not credited merely because this benchmark or unrelated CI succeeds.
