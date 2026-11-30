"""Keep the cross-revision benchmark workload and compile diagnostics intact."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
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


class CrossRevisionFixtureTest(unittest.TestCase):
    def setUp(self):
        self.fixture = (ROOT / "rust/tests/indexing_throughput.rs").read_text()
        self.current = (ROOT / "rust/src/api/search_engine.rs").read_text()

    def test_current_api_preserves_the_entire_fixture(self):
        self.assertEqual(MEASURE.fixture_for_revision(self.fixture, self.current), self.fixture)

    def test_older_api_only_omits_the_new_default_scope_argument(self):
        # This is the baseline's pre-extension signature, including both match
        # flags, grouping and cancellation. None must not shift any of them.
        old_api = """pub fn search_exact(
            &self, query: String, facets: Vec<String>, limit: u32, offset: u32,
            order: ResultsOrder, match_nikud: bool, match_taamim: bool,
            grouping: Option<ResultGrouping>, cancel_request_id: Option<u32>,
        ) -> anyhow::Result<Vec<SearchResult>> {"""
        adapted = MEASURE.fixture_for_revision(self.fixture, old_api)
        self.assertEqual(adapted, self.fixture.replace(MEASURE._BOLD_ARGUMENT, "", 1).replace(MEASURE._RANGE_ARGUMENT, "", 1))
        self.assertIn("                false,\n                false,\n                None,\n                None,\n            )", adapted)

    def test_unknown_signature_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "unsupported exact-search signature"):
            MEASURE.fixture_for_revision(self.fixture, "pub fn search_exact(&self, query: String) -> () {")

    def test_ambiguous_adaptation_is_rejected(self):
        for fixture in [self.fixture.replace(MEASURE._BOLD_ARGUMENT, ""), self.fixture + MEASURE._BOLD_ARGUMENT]:
            with self.subTest(markers=fixture.count(MEASURE._BOLD_ARGUMENT)):
                with self.assertRaisesRegex(ValueError, "cannot identify"):
                    MEASURE.fixture_for_revision(fixture, self.current)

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
