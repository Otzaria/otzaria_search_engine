"""The scenario comparison keeps result changes fatal and restores what it injects."""
import importlib.util
import json
import contextlib
import io
from pathlib import Path
import subprocess
import tempfile
import unittest
import unittest.mock


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("perf_scenarios", ROOT / "tool/perf_scenarios.py")
PERF = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PERF)


def summary(scenario, digest="a", cold=10.0):
    return {"kind": "summary", "scenario": scenario, "digest": digest, "identity_digest": "i",
            "counts_digest": "c", "total": 5, "truncated": False,
            "variants": {"cold": {"total_ms": {"p50": cold}}, "warm": {"total_ms": {"p50": 1.0}}}}


class CompareTest(unittest.TestCase):
    def test_same_results_compare_timings_only(self):
        changes, rows = PERF.compare({"base": [[summary("x")]], "head": [[summary("x", cold=20.0)]]})
        self.assertEqual(changes, [])
        self.assertEqual(rows[0]["cold"]["ratios"], [2.0])
        self.assertIn("| x | cold | 10.0 | 20.0 | 2.00 |", PERF.table(rows, ["base", "head"]))

    def test_a_different_digest_is_a_result_change(self):
        changes, _ = PERF.compare({"base": [[summary("x")]], "head": [[summary("x", digest="b")]]})
        self.assertEqual([c["scenario"] for c in changes], ["x"])

    def test_report_fails_on_result_changes_unless_allowed(self):
        runs = {"base": [[summary("x")]], "head": [[summary("x", digest="b")]]}
        with tempfile.TemporaryDirectory() as directory:
            self.assertEqual(PERF.report(runs, Path(directory), False), 1)
            self.assertEqual(PERF.report(runs, Path(directory), True), 0)
            self.assertTrue(json.loads((Path(directory) / "comparison.json").read_text())["result_changes"])


class BisectTest(unittest.TestCase):
    def test_anything_but_a_verdict_is_a_skip(self):
        with tempfile.TemporaryDirectory() as directory:
            reference = Path(directory) / "reference.jsonl"
            reference.write_text(json.dumps(summary("missing")) + "\n")
            args = PERF.argparse.Namespace(reference=reference, scenario="missing", variant="cold", threshold=1.25,
                                           criterion="time", runner=None, out=Path(directory) / "out",
                                           index=None, library_db=None, lexical_db=None, only=None, runs=None,
                                           typing_runs=None)
            with unittest.mock.patch.object(PERF, "build", side_effect=subprocess.CalledProcessError(1, "cargo")):
                self.assertEqual(PERF.command_bisect(args), 125)
            with unittest.mock.patch.object(PERF, "build", return_value=Path("x")), \
                    unittest.mock.patch.object(PERF, "run", return_value=[summary("missing", cold=None)]):
                self.assertEqual(PERF.command_bisect(args), 125)


class InjectionTest(unittest.TestCase):
    def test_injected_runner_is_removed_afterwards(self):
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            (checkout / "rust/src/api").mkdir(parents=True)
            (checkout / "rust/tests").mkdir(parents=True)
            (checkout / "rust/src/api/search_engine.rs").write_text((ROOT / "rust/src/api/search_engine.rs").read_text())
            with PERF.injected(checkout, ROOT):
                self.assertTrue((checkout / PERF.RUNNER).exists())
                self.assertTrue((checkout / PERF.MANIFEST).exists())
            self.assertFalse((checkout / PERF.RUNNER).exists())
            self.assertFalse((checkout / PERF.MANIFEST).exists())

    def test_gate_fails_only_classes_over_their_budget(self):
        with tempfile.TemporaryDirectory() as directory:
            samples = Path(directory) / "samples.txt"
            budgets = Path(directory) / "budgets.json"
            values = list(range(1, 21))
            samples.write_text("OTZARIA_SEARCH_SAMPLE " + json.dumps(
                {"class": "a", "variant": "cold", "samples_ms": values}) + "\n")
            for limit, code in ((None, 0), (19, 0), (18, 1)):
                budget = {} if limit is None else {"a": {"cold": {"p95_ms": limit}}}
                budgets.write_text(json.dumps({"budgets": budget}))
                completed = subprocess.run(
                    ["python3", str(ROOT / "tool/perf_scenarios.py"), "gate", "--samples", str(samples),
                     "--budgets", str(budgets)], capture_output=True, text=True)
                self.assertEqual(completed.returncode, code, completed.stdout)
                self.assertEqual("::warning title=Release gate has no budgets::" in completed.stdout, limit is None)


class GateCoverageTest(unittest.TestCase):
    def gate(self, records, budget):
        with tempfile.TemporaryDirectory() as directory:
            samples = Path(directory) / "samples.txt"
            budgets = Path(directory) / "budgets.json"
            samples.write_text("".join("OTZARIA_SEARCH_SAMPLE " + json.dumps(record) + "\n" for record in records))
            budgets.write_text(json.dumps({"budgets": budget}))
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = PERF.command_gate(PERF.argparse.Namespace(samples=samples, budgets=budgets))
            return code, output.getvalue()

    def sample(self, cls="exact", variant="cold", values=None):
        return {"class": cls, "variant": variant, "samples_ms": [1] * 20 if values is None else values}

    def test_every_budgeted_class_and_variant_needs_measurements(self):
        budget = {"exact": {"cold": {"p95_ms": 2}, "warm": {"p95_ms": 2}}}
        for records in ([], [self.sample("fuzzy")], [self.sample()], [self.sample(values=[])],
                        [self.sample(), self.sample(variant="warm", values=[1] * 19)]):
            with self.subTest(records=records):
                self.assertEqual(self.gate(records, budget)[0], 1)
        self.assertEqual(self.gate([self.sample(), self.sample(variant="warm")], budget)[0], 0)

    def test_report_only_classes_are_allowed_but_an_empty_run_is_not(self):
        self.assertEqual(self.gate([self.sample()], {})[0], 0)
        self.assertEqual(self.gate([], {})[0], 1)
        budget = {"exact": {"cold": {"p95_ms": 2}}}
        self.assertEqual(self.gate([self.sample(), self.sample("fuzzy")], budget)[0], 0)

    def test_invalid_samples_and_budgets_cannot_pass(self):
        budget = {"exact": {"cold": {"p95_ms": 2}}}
        for invalid in (float("nan"), float("inf"), -1, True, None, "1"):
            with self.subTest(invalid=invalid):
                self.assertEqual(self.gate([self.sample(values=[invalid] + [1] * 20)], budget)[0], 1)
                if invalid is not None:  # A null budget deliberately leaves a class report-only.
                    self.assertEqual(self.gate([self.sample()], {"exact": {"cold": {"p95_ms": invalid}}})[0], 1)


if __name__ == "__main__":
    unittest.main()
