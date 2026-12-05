"""Keep the cross-revision benchmark workload and compile diagnostics intact."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "measure_indexing_responsiveness", ROOT / "tool/measure_indexing_responsiveness.py"
)
MEASURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MEASURE)


def without_optional_arguments(source):
    """The engine source as a base predating the optional bold-only and line-range scopes."""
    source = re.sub(r",\s*bold_only: Option<bool>", "", source)
    return re.sub(r",\s*line_ranges: Option<Vec<BookLineRange>>", "", source)


class CrossRevisionFixtureTest(unittest.TestCase):
    def setUp(self):
        self.fixture = (ROOT / "rust/tests/indexing_throughput.rs").read_text()
        self.current = MEASURE.engine_sources(ROOT)

    def adapt(self, base, fixture=None):
        return MEASURE.fixture_for_revision(fixture or self.fixture, base, self.current)

    def test_current_api_preserves_the_entire_fixture(self):
        self.assertEqual(self.adapt(self.current), self.fixture)

    def test_every_marked_call_is_a_known_search_call(self):
        names = {name for name, _ in MEASURE.marked_calls(self.fixture)}
        self.assertIn("search_exact", names)
        self.assertLessEqual(names, {"search_exact", "search_fuzzy", "search_advanced", "count_exact_with_status",
                                     "count_by_book_exact_with_status", "count_user_regex", "count_by_book_user_regex"})

    def test_older_api_only_omits_the_new_default_scope_arguments(self):
        # A base without the optional scopes keeps every other argument, including both
        # match flags, grouping and cancellation; None must not shift any of them.
        adapted = self.adapt(without_optional_arguments(self.current))
        expected = "".join(line for line in self.fixture.splitlines(keepends=True)
                           if not MEASURE._MARKER.match(line.strip()))
        self.assertEqual(adapted, expected)
        self.assertIn("                false,\n                false,\n                grouping,\n                None,\n            )",
                      adapted)

    def test_a_base_with_only_one_scope_keeps_that_argument(self):
        adapted = self.adapt(re.sub(r",\s*line_ranges: Option<Vec<BookLineRange>>", "", self.current))
        self.assertIn("optional bold-only scope", adapted)
        self.assertNotIn("None, // measurement adapter: optional line-range scope", adapted)

    def test_other_differences_are_unsupported_not_errors(self):
        for base in ["pub fn search_exact(&self, query: String) -> () {",
                     re.sub(r"(pub fn search_exact\(\s*&self,)", r"\1 extra: u8,", self.current)]:
            with self.assertRaisesRegex(MEASURE.AdapterUnsupported, "search_exact: the base signature differs"):
                self.adapt(base)

    def test_signatures_are_found_by_method_not_by_text_position(self):
        # A same-named free function first, generics, a renamed parameter and a method in
        # another file of the crate all leave the workload unchanged.
        decoy = "pub fn search_exact(query: String) -> u8 { 0 }\n"
        moved = re.sub(r"pub fn search_exact\(\s*&self,\s*query: String",
                       "pub fn search_exact<Q: Into<String>>(&self, text: String", self.current)
        self.assertEqual(self.adapt(decoy + moved), self.fixture)

    def test_a_head_only_optional_argument_is_dropped_by_name(self):
        head = re.sub(r"(pub fn search_exact\(.*?)(\)\s*->)", r"\1 extra: Option<u8>,\2", self.current, count=1, flags=re.S)
        fixture = self.fixture.replace(MEASURE._RANGE_ARGUMENT, MEASURE._RANGE_ARGUMENT
                                       + "                None, // measurement adapter: optional extra\n", 1)
        self.assertEqual(MEASURE.fixture_for_revision(fixture, head, head), fixture)
        self.assertEqual(MEASURE.fixture_for_revision(fixture, self.current, head), self.fixture)

    def test_ambiguous_adaptation_is_rejected(self):
        for fixture in [self.fixture + MEASURE._BOLD_ARGUMENT,
                        self.fixture.replace(MEASURE._BOLD_ARGUMENT, MEASURE._BOLD_ARGUMENT * 2, 1),
                        self.fixture.replace("optional line-range scope", "optional no_such_parameter", 1)]:
            with self.subTest():
                with self.assertRaisesRegex(ValueError, "cannot identify"):
                    self.adapt(self.current, fixture)

    def test_scenario_runner_adapts_like_the_fixture(self):
        runner = (ROOT / "rust/tests/regression_scenarios.rs").read_text()
        self.assertEqual(self.adapt(self.current, runner), runner)
        self.assertNotIn("None, // measurement adapter", self.adapt(without_optional_arguments(self.current), runner))


class ComparisonTest(unittest.TestCase):
    def record(self, revision, repeat, digest="a", ms=1.0, variant="cold"):
        return {"class": "exact", "variant": variant, "revision": revision, "repeat": repeat,
                "digest": digest, "hits": 1, "total": None, "truncated": False, "samples_ms": [ms] * 3}

    def test_identical_results_and_timings_pass_quietly(self):
        changes, warnings, summary = MEASURE.compare_matrix(
            [self.record(r, n) for n in range(2) for r in ("before", "after")])
        self.assertEqual((changes, warnings), ([], []))
        self.assertEqual(summary[0]["before"]["n"], 6)
        self.assertIsNone(summary[0]["before"]["p95"])

    def test_a_changed_digest_is_a_result_change(self):
        changes, _, _ = MEASURE.compare_matrix([self.record("before", 0), self.record("after", 0, digest="b")])
        self.assertEqual(changes[0]["before"], [("a", 1, None, False)])
        self.assertEqual(changes[0]["after"], [("b", 1, None, False)])

    def test_only_a_slowdown_in_every_repetition_warns(self):
        slow = [self.record("before", n) for n in range(2)] + [self.record("after", n, ms=2.0) for n in range(2)]
        self.assertEqual(len(MEASURE.compare_matrix(slow)[1]), 1)
        mixed = slow[:3] + [self.record("after", 1, ms=1.0)]
        self.assertEqual(MEASURE.compare_matrix(mixed)[1], [])

    def test_core_cases_add_four_and_eight_only_when_there_are_more(self):
        names = lambda n: [name for name, _, _ in MEASURE.core_cases(list(range(n)))]
        self.assertEqual(names(4), ["two-core-normal", "available-cores-normal", "two-core-economy"])
        self.assertEqual(names(10), ["two-core-normal", "four-core-normal", "eight-core-normal",
                                     "available-cores-normal", "two-core-economy"])

    def test_describe_withholds_tails(self):
        self.assertIsNone(MEASURE.describe([1.0] * 19)["p95"])
        self.assertEqual(MEASURE.describe([float(v) for v in range(1, 21)])["p95"], 19.0)
        self.assertEqual(MEASURE.describe([float(v) for v in range(1, 101)])["p99"], 99.0)

    def test_same_checkout_is_refused_before_any_output_or_build(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "must-not-be-created"
            completed = subprocess.run(
                [sys.executable, str(ROOT / "tool/measure_indexing_responsiveness.py"),
                 "--base", str(ROOT / "test/.."), "--head", str(ROOT), "--out", str(output)],
                capture_output=True, text=True,
            )
            self.assertEqual(completed.returncode, 2)
            self.assertIn("base and head must be different checkouts", completed.stderr)
            self.assertFalse(output.exists())

    def test_failed_build_keeps_the_actual_compiler_error(self):
        diagnostic = "error[E0061]: wrong argument count\n  --> rust/tests/indexing_throughput.rs:168:14\n"
        completed = subprocess.CompletedProcess(
            args=["cargo", "test"], returncode=101,
            stdout=json.dumps({"reason": "compiler-message", "message": {"rendered": diagnostic}}) + "\n",
        )
        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            with patch.object(MEASURE.subprocess, "run", return_value=completed):
                with contextlib.redirect_stderr(stderr):
                    with self.assertRaises(subprocess.CalledProcessError) as caught:
                        MEASURE.build(ROOT, "before", Path(directory), {})
        self.assertEqual(caught.exception.returncode, 101)
        self.assertEqual(stderr.getvalue(), diagnostic)


if __name__ == "__main__":
    unittest.main()
