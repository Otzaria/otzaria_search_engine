import copy
import json
import tempfile
import unittest
from pathlib import Path

from results import CASES, TEST_NAME, overlap_indices, statistics, validate


class MeasurementAcceptanceTests(unittest.TestCase):
    def test_spool_witness_excludes_earlier_inflight_and_final_samples(self):
        witness = {'size_bytes': 4096, 'completed_stream_records_after_observation': 3}
        self.assertEqual(overlap_indices(10, witness), [4, 5, 6, 7, 8])
        self.assertEqual(overlap_indices(5, witness), [])
        self.assertEqual(overlap_indices(10, None), [])

    def test_zero_size_spool_is_not_a_start_witness(self):
        with self.assertRaises(AssertionError):
            overlap_indices(10, {'size_bytes': 0, 'completed_stream_records_after_observation': 0})

    def test_quantiles_do_not_invent_tail_information(self):
        self.assertIsNone(statistics(range(19))['p95'])
        self.assertIsNone(statistics(range(99))['p99'])
        self.assertEqual(statistics(range(1, 101))['p99'], 99)
        self.assertEqual(statistics([])['n'], 0)

    def fixture(self, root):
        process = {'exit_code': 0, 'terminated': False, 'assigned_before_resume': True,
                   'owned_job_empty': True, 'cleanup_errors': [], 'natural_exit': True}
        (root / 'process.json').write_text(json.dumps(process))
        (root / 'stdout.log').write_text('test ' + TEST_NAME + ' ... ok\n'
             'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 1.00s\n')
        rows = [{'kind': 'setup', 'docs': 100, 'snapshot': 'abc', 'segments': []}]
        for q, order, group, offset in CASES:
            rows.append({'kind': 'stream', 'query': q, 'order': order, 'grouping': group,
                         'offset': offset, 'first_ms': 2.0, 'total_ms': 4.0, 'first_size': 1,
                         'hits': 1, 'total': 1, 'groups': None, 'truncated': False,
                         'digest': 'a', 'identity_digest': 'b', 'text_digest': 'c', 'highlight_digest': 'd'})
        self.write_rows(root, rows)
        return rows

    def write_rows(self, root, rows):
        (root / 'records.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in rows))

    def test_complete_search_accepts_actual_case_inventory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.fixture(root)
            self.assertEqual(len(validate(root, 'search', 1)['streams']), 16)

    def test_leading_manifest_is_returned_and_others_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rows = self.fixture(root)
            manifest = {'kind': 'manifest', 'build': {'git_sha': 'x'}}
            self.write_rows(root, [manifest] + rows)
            self.assertEqual(validate(root, 'search', 1)['manifest'], manifest)
            for misplaced in (rows[:1] + [manifest] + rows[1:], [manifest, manifest] + rows):
                self.write_rows(root, misplaced)
                with self.assertRaises(AssertionError):
                    validate(root, 'search', 1)

    def test_terminated_or_partial_stage_cannot_be_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rows = self.fixture(root)
            self.write_rows(root, rows[:-1])
            with self.assertRaises(AssertionError):
                validate(root, 'search', 1)
            self.write_rows(root, rows)
            process = json.loads((root / 'process.json').read_text())
            process['terminated'] = True
            (root / 'process.json').write_text(json.dumps(process))
            with self.assertRaises(AssertionError):
                validate(root, 'search', 1)

    def test_result_drift_rejected_even_with_success_footer(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rows = self.fixture(root)
            expected = validate(root, 'search', 1)['fingerprints']
            changed = copy.deepcopy(rows)
            changed[1]['identity_digest'] = 'changed'
            self.write_rows(root, changed)
            with self.assertRaises(AssertionError):
                validate(root, 'search', 1, expected=expected)

    def test_missing_first_result_does_not_turn_into_zero_latency(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rows = self.fixture(root)
            rows[1]['first_ms'] = None
            self.write_rows(root, rows)
            with self.assertRaises(AssertionError):
                validate(root, 'search', 1)


if __name__ == '__main__':
    unittest.main()
