# Windows Release corpus measurements for issue 2996

Measured on 2026-12-02. [Run 46866995204](https://github.com/Otzaria/otzaria_search_engine/actions/runs/46866995204) completed all five planned paired rounds on one Windows runner. Economy mode reduced the observed process-memory peaks while making indexing take longer. For the four-book stress set, the median sampled root working-set peak fell by **67.6%** in index-only runs and **64.3%** during the mixed search/indexing phases; median index-only duration increased **22.0%**, and mixed elapsed duration increased **14.5%**.

These are descriptive results for the existing engine snapshot and this corpus selection. The comparison is normal versus economy mode on the same code, not a historical-code speedup, a latency SLO, or full Flutter-app performance.

## What ran

| Item | Observed scope |
| --- | --- |
| Engine source | `ee0555d14522fdf836cfd0aed52368aea6f6955c`; all 395 original source hashes checked before/after child commands |
| Research/harness commit | `c981e04644dad21288eb46b4f170c58aa8e689fa` |
| Platform | Windows Server 2022, runner image `20261129.381.1`, four logical processors, approximately 16 GiB physical memory |
| Build | Rust 1.99.0, Windows MSVC, Release, locked dependencies, `--no-default-features --features sqlite-bundled`; build excluded from timing windows |
| Corpus | Public `v41-20261126162443`; digest-verified database of 4,352,114,688 bytes |
| Initial index | 225 deterministically selected books, **777,054 actual indexed documents**, two segments; initial setup took 25.126 seconds inside the engine |
| Stress set | Four largest books, **536,165 actual documents** per index-only/mixed run |
| Repetition | Five paired rounds, ordered normal/economy, economy/normal, normal/economy, economy/normal, normal/economy |
| Search observations | 1,680 baseline streams plus 53,197 accepted mixed streams; **54,877 accepted measured streams** overall |
| Exclusions | Warmup/pilot excluded; 630 measured mixed boundary streams retained but excluded from overlap statistics |
| Completion | 42 controller stages, 25 measured phases, 752.006 seconds overall; source/final database hashes preserved, all owned Jobs empty |

The selection is a fixed sample of the public database, including its five largest books, rather than the whole library or a statistically representative sample. The full ID/line-count selection is preserved in [run-provenance.json](run-provenance.json). Reported metadata lines and actual indexed-document counts are separate checks even though they agreed here.

## Memory and indexing tradeoff

Each table value is the median of **five per-launch observations**. The headline percentages compare the two mode medians; they are not the median of the five paired ratios. [paired-rounds.csv](paired-rounds.csv) preserves the individual paired values and ratios. A working-set sample is resident memory at an observation, while private bytes and OS high-water observations are different metrics. Full ranges, private-byte observations and separately named OS peak observations are in [launch-summary.json](launch-summary.json) and [launches.csv](launches.csv).

| Scenario | Mode | Median seconds | Median sampled root WS peak (MiB) | Median sampled whole-Job WS sum peak (MiB) | Median sampled root private peak (MiB) |
| --- | --- | --- | --- | --- | --- |
| Index only | Normal | 11.908 | 274.47 | 285.08 | 296.13 |
| Index only | Economy | 14.527 | 88.81 | 99.41 | 91.77 |
| Mixed elapsed | Normal | 16.675 | 293.23 | 303.84 | 306.62 |
| Mixed elapsed | Economy | 19.087 | 104.74 | 115.34 | 103.46 |

The `index` record measures the index-only call. The stock mixed timer spans the search loop and join, including a possibly overhanging final search: the mixed rows therefore report **mixed elapsed**, not an exact indexing-work duration. Both records exclude writer opening, the following rollback and any final commit; the initial setup index separately includes commit and optimize. Repeated search streams within a launch are not independent experimental launches.

Normal mode reported a preparation-memory counter peak of **100,673,536 bytes** and **679,506,567 spilled bytes** in each measured index/mixed phase. Economy mode reported **2,172,928 bytes** and **709,994,385 spilled bytes**, respectively. The preparation counter covers source capacities and prepared-document upper bounds; it is not process RSS or a whole-process cap. The `buffered_bytes` counter returned to zero at completion; peak, spill and timing counters remain nonzero. The counter's difference from 96 MiB is not, by itself, evidence of an allocation-budget violation.

On this host, economy mode traded additional spill and longer indexing intervals for substantially smaller observed process footprints. The four mixed search cases also had lower pooled p99 callback times in economy mode, but this one-host experiment does not establish a universal speedup or confidence interval.

## Search latency while indexing was active

The measured operation requests at most **100 results**, with callbacks in batches of up to **50**. `first_ms` ends at the first nonempty engine callback; `total_ms` ends when that bounded stream finishes. It does not mean rendering first paint or returning every matching document. Counts, grouping, hit identities, text and highlight fingerprints remain checked separately.

The table pools accepted overlap samples across the five launches per mode. Every mixed phase contained all four cases. Counts differ because a longer indexing interval permits more searches; they are observation counts, not thousands of independent experimental repetitions.

| Mode | Query | Order | Accepted n | First median ms | First p95 ms | First p99 ms | Bounded stream p99 ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Normal | אמר | catalogue | 5925 | 0.877 | 1.168 | 1.442 | 2.603 |
| Normal | אמר | relevance | 5925 | 1.310 | 1.770 | 2.198 | 4.052 |
| Normal | שבת | catalogue | 5924 | 4.300 | 5.313 | 6.065 | 8.775 |
| Normal | שבת | relevance | 5925 | 1.094 | 1.502 | 1.857 | 3.808 |
| Economy | אמר | catalogue | 7376 | 0.825 | 1.046 | 1.222 | 2.268 |
| Economy | אמר | relevance | 7376 | 1.214 | 1.616 | 1.837 | 3.344 |
| Economy | שבת | catalogue | 7372 | 4.103 | 4.884 | 5.504 | 7.942 |
| Economy | שבת | relevance | 7374 | 1.009 | 1.347 | 1.542 | 3.170 |

The pooled improvements do not hold for every paired median or maximum. In round five, economy's first-callback medians were slightly higher for אמר/catalogue and שבת/relevance, and its bounded-stream median was higher for אמר/catalogue. Across all accepted mixed samples, the maximum bounded-stream time for שבת/relevance was **10.7223 ms** in economy versus **7.2766 ms** in normal mode, despite the lower economy p99. The raw archive preserves individual samples for every round; [latency.csv](latency.csv) retains maxima for each pooled scenario/cache-class cell.

### How the overlap window was established

Before each mixed phase, the private index contained no preparation spool. A newly created, nonempty `.otzaria-prepare-*` file witnessed actual book preparation. The recorder then excluded all already-complete stream records, the next possibly in-flight record, and the final stream that could outlive indexing. This proves an interval after observed preparation and before later indexing-thread completion, not continuous simultaneous CPU execution. The exact 12 pilot/measured witnesses, cutoffs and case counts are in [overlap-witnesses.json](overlap-witnesses.json); only ten measured phases contribute to the table.

## Baseline search and cache limits

Each baseline case has **105 observations**: 21 in each of five fresh processes. The five first-per-case observations are separately labelled `first_in_process`; the other 100 are `subsequent_in_process`. OS and index page caches were not flushed, and the first sample is not a disk-cold measurement. The mixed accepted samples are subsequent-in-process observations, so baseline and mixed p99 values should not be treated as a controlled cold/warm comparison.

| Query | Order | Grouping | Offset | First median ms | First p95 ms | First p99 ms | Bounded stream p99 ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| אמר | catalogue | none | 0 | 0.667 | 0.873 | 2.220 | 2.945 |
| אמר | relevance | none | 0 | 0.478 | 0.685 | 3.340 | 5.296 |
| פיקוח נפש | catalogue | none | 0 | 2.381 | 2.726 | 3.682 | 6.715 |
| פיקוח נפש | relevance | none | 0 | 1.324 | 2.141 | 2.389 | 4.191 |
| קריאת שמע | catalogue | none | 0 | 4.960 | 6.747 | 7.021 | 15.306 |
| קריאת שמע | relevance | none | 0 | 0.850 | 1.033 | 2.798 | 4.730 |
| רמבם | catalogue | none | 0 | 2.511 | 2.934 | 4.155 | 4.643 |
| רמבם | relevance | none | 0 | 0.351 | 0.588 | 1.608 | 2.248 |
| שבת | catalogue | none | 0 | 3.409 | 5.343 | 9.774 | 11.749 |
| שבת | catalogue | same section | 0 | 2.950 | 3.372 | 10.050 | 13.513 |
| שבת | catalogue | same section | 100 | 2.343 | 2.581 | 2.738 | 6.501 |
| שבת | catalogue | identical text | 0 | 3.277 | 3.786 | 21.605 | 23.351 |
| שבת | catalogue | identical text | 100 | 1.685 | 2.152 | 2.274 | 4.706 |
| שבת | relevance | none | 0 | 0.404 | 1.899 | 3.208 | 4.589 |
| תורה | catalogue | none | 0 | 3.031 | 3.747 | 4.091 | 11.099 |
| תורה | relevance | none | 0 | 0.339 | 0.543 | 2.681 | 3.935 |

These baseline rows include all 105 observations per case. [latency.csv](latency.csv) and [summary.json](summary.json) preserve all 64 scenario/cache-class cells, including the first/subsequent split. Quantiles use descriptive nearest rank: p95 requires at least 20 observations and p99 at least 100. The first-in-process groups contain only five observations, so their p95 and p99 are deliberately absent. No confidence interval is inferred from five launches.

## Correctness and process evidence

The accepted run retained one 777,054-document published index snapshot and two identical segment descriptions across searches and stress phases. The four-book stress count stayed 536,165 in both modes and every round. The sixteen query/order/group/offset fingerprint records are preserved in [result-fingerprints.json](result-fingerprints.json); their counts, returned hits, truncation flags and identity/text/highlight digests agreed across all relevant samples. This is correctness evidence for the selected cases, not exhaustive search coverage.

All 25 measured phases finished with a natural root exit of zero, an empty owned Job and no forced termination or cleanup error. Every sampled process was retained in the whole-Job accounting. The root is separately bound to its executable image, PID and creation FILETIME. Shared resident pages may be counted in more than one process in the whole-Job sum, and 100 ms sampling can miss short-lived members or between-sample peaks; neither number is total Flutter-app RSS.

Twelve image-query failures occurred during **build setup only** and were accepted only after positive exit observations on the same retained handles. Their missing image/memory values and original errors remain explicit. No such event was recorded in the measured phases. This is not a claim that every possible sampling gap is known. [sampling-coverage.json](sampling-coverage.json) keeps the exact observed counts; the raw process receipts keep the wait traces. The separate deterministic Windows diagnostic injected its error deliberately and is not presented as an OS-generated failure.

The 22 portable acceptance controls and four actual Windows ownership controls preceded setup. Intentional timeout/build-child cleanup controls and the build-only descendant-cleanup policy are separate from the stricter natural-completion rule for measured phases. Earlier failed or inconclusive attempts remain listed in [earlier-runs.json](earlier-runs.json), with zero measured-round credit.

## Reproduce and review the source boundary

The [harness guide](../../../tool/windows_corpus/README.md) documents the separate manual workflow, pinned public inputs, pilot-fit check, 5,400-second controller budget including 120 seconds for cleanup, and disk/memory floors. The ordinary Rust/Semantic quality matrix was restored unchanged; a small automatic CI job covers the 22 standard-library controls. The manual benchmark is not an ordinary PR matrix result.

This result was executed on research commit `c981e04644dad21288eb46b4f170c58aa8e689fa`, with engine source `ee0555d14522fdf836cfd0aed52368aea6f6955c`. The documentation branch starts from `284e34172715bc94d451104cc87f9c04c1028349`. That newer base changes the nonoptional semantic-sidecar dependency revision in Cargo.toml/lock, plus two semantic source files; the dependency is selected even when its default features are disabled. Consequently this result does **not** claim runtime validation of the newer engine base. The published manual workflow checks out the old engine separately and keeps its exact source guards, while recording its own harness/workflow identity separately. That publication-layout change has not been represented as another measurement run.

The remaining work described in [the issue's 20 November update](https://github.com/Otzaria/otzaria/issues/2996#issuecomment-7033425456) was repeated real-corpus Windows Release measurement and a tradeoff report. Earlier implementation, snapshot and cancellation fixes were recorded there as complete. This report covers the standalone lexical-engine measurements. It does not newly execute Flutter pagination/cancellation races, full-app UI first paint, semantic ONNX inference, private user corpora or other hardware.

## Durable evidence

- [Original verified raw archive](raw-run-46866995204.zip): 2,442,043 bytes, 216 members, SHA-256 `3b5b8c5c9ddf7f824daf8c47a9b71ad3016b6bf888ed952226409da6db8fc4c2`. It contains only measurement records/logs/receipts; no corpus database, index, executable, build cache or model is included.
- [Run/source/corpus provenance](run-provenance.json), including the executable digest and exact selection.
- [Generated summary](summary.json): public copy with CRLF line endings normalized to LF, SHA-256 `6e9d8196c2e6cba786bfa6c21de8f539a6fe20cc633b297dde6613ca91058217`. Its parsed JSON is identical to the original `summary.json` in the raw archive, whose SHA-256 is `05d32b932c3c310a5d35e53d09d9fb034b4504c60a97d2cf089ba59a85e0c5e2`.
- [Per-launch values](launches.csv), [paired round ratios](paired-rounds.csv), [all latency cells](latency.csv), and [descriptive per-launch distributions](launch-summary.json).
- [File hashes](hashes.json) bind the public files, including the summary's documented line-ending normalization. Numeric CSV/JSON values retain their precision; only displayed tables are rounded.
