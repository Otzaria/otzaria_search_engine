"""Negative admission controls for root identity and whole-Job accounting."""
import copy
import unittest

from resources import summarize_owned_tree


class OwnedMemoryContract(unittest.TestCase):
    def setUp(self):
        self.exe = r'C:\owned\engine.exe'
        self.process = {'pid': 10, 'creation_filetime': 100, 'executable': self.exe,
                        'image_path': self.exe, 'assigned_before_resume': True,
                        'resume_previous_suspend_count': 1, 'natural_exit': True,
                        'exit_code': 0, 'terminated': False, 'owned_job_empty': True,
                        'cleanup_errors': []}
        self.root = {'pid': 10, 'creation_filetime': 100, 'image_path': self.exe,
                     'in_owned_job': True, 'working_set_bytes': 100,
                     'private_bytes': 80, 'os_peak_working_set_bytes': 120}
        self.child = {'pid': 11, 'creation_filetime': 110,
                      'image_path': r'C:\Windows\System32\conhost.exe',
                      'in_owned_job': True, 'working_set_bytes': 30,
                      'private_bytes': 20, 'os_peak_working_set_bytes': 35}
        self.samples = [{'elapsed_seconds': 0.1, 'processes': [self.root, self.child]},
                        {'elapsed_seconds': 0.2, 'processes': [dict(self.root, working_set_bytes=110)]}]

    def check(self, samples=None, process=None):
        return summarize_owned_tree(samples if samples is not None else self.samples,
                                    process if process is not None else self.process, self.exe)

    def test_all_children_counted_and_root_scope_separate(self):
        result = self.check()
        self.assertEqual(result['resource_summary']['sampled_root_working_set_peak_bytes'], 110)
        self.assertEqual(result['resource_summary']['sampled_tree_working_set_peak_bytes'], 130)
        self.assertEqual(result['resource_summary']['sampled_root_private_peak_bytes'], 80)
        self.assertEqual(result['resource_summary']['sampled_tree_private_peak_bytes'], 100)
        self.assertEqual(len(result['process_inventory']), 2)
        self.assertFalse(result['memory_scope']['children_excluded'])
        # A different, still-owned image is retained, not admitted by a name allowlist.
        self.child['image_path'] = r'C:\owned\other-helper.exe'
        self.assertEqual(len(self.check()['process_inventory']), 2)

    def test_reject_unowned_or_missing_image_child(self):
        for field, value in [('in_owned_job', False), ('image_path', ''), ('image_path', 'relative.exe')]:
            with self.subTest(field=field, value=value):
                samples = copy.deepcopy(self.samples)
                samples[0]['processes'][1][field] = value
                with self.assertRaises(AssertionError):
                    self.check(samples)

    def test_reject_root_image_or_creation_drift(self):
        for field, value in [('image_path', r'C:\other\engine.exe'), ('creation_filetime', 101)]:
            with self.subTest(field=field):
                samples = copy.deepcopy(self.samples)
                samples[0]['processes'][0][field] = value
                with self.assertRaises(AssertionError):
                    self.check(samples)

    def test_reject_image_change_with_same_identity(self):
        samples = copy.deepcopy(self.samples)
        samples[1]['processes'].append(dict(self.child, image_path=r'C:\other\helper.exe'))
        with self.assertRaises(AssertionError):
            self.check(samples)

    def test_reject_forced_failed_or_incomplete_completion(self):
        for field, value in [('terminated', True), ('natural_exit', False), ('exit_code', 1),
                             ('owned_job_empty', False), ('cleanup_errors', ['failed']),
                             ('assigned_before_resume', False), ('resume_previous_suspend_count', 0)]:
            with self.subTest(field=field):
                with self.assertRaises(AssertionError):
                    self.check(process=dict(self.process, **{field: value}))

    def test_reject_missing_exact_root(self):
        with self.assertRaises(AssertionError):
            self.check([{'elapsed_seconds': 0.1, 'processes': [self.child]}])

    def test_reject_duplicate_member_or_invalid_sample(self):
        samples = copy.deepcopy(self.samples)
        samples[0]['processes'].append(copy.deepcopy(self.child))
        with self.assertRaises(AssertionError):
            self.check(samples)
        samples = copy.deepcopy(self.samples)
        samples[0]['processes'][1]['working_set_bytes'] = -1
        with self.assertRaises(AssertionError):
            self.check(samples)
        with self.assertRaises(AssertionError):
            self.check(list(reversed(self.samples)))


if __name__ == '__main__':
    unittest.main()
