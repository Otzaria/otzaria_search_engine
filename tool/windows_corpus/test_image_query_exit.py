"""Portable error/budget controls; actual Windows exit evidence is separate."""
import unittest
from unittest.mock import Mock, patch

from owned_job import OwnedJob


class ImageQueryExitTests(unittest.TestCase):
    def setUp(self):
        self.handle = object()
        self.primary = PermissionError(13, 'Access is denied.')
        self.primary.winerror = 5
        self.job = OwnedJob.__new__(OwnedJob)
        self.job.started = 1.0
        self.job.record = {}
        self.job.api = Mock()
        self.job.api.times.return_value = {'creation_filetime': 123, 'kernel_100ns': 7, 'user_100ns': 9}
        self.job.api.exited.return_value = True

    def invoke(self, deadline=11.0):
        with patch('owned_job.time.monotonic', return_value=10.0):
            try:
                raise self.primary
            except OSError as error:
                return self.job.confirm_image_query_exit(self.handle, 42, error, deadline)

    def event(self):
        events = self.job.record['image_query_exit_events']
        self.assertEqual(len(events), 1)
        return events[0]

    def assert_original_failure(self, deadline=11.0):
        with self.assertRaises(PermissionError) as observed:
            self.invoke(deadline)
        self.assertIs(observed.exception, self.primary)
        self.assertEqual(self.event()['original_winerror'], 5)
        self.assertIn('PermissionError', self.event()['original_traceback'])

    def test_positive_same_handle_exit_retains_missing_sample(self):
        self.invoke()
        self.job.api.times.assert_called_once_with(self.handle)
        self.job.api.exited.assert_called_once_with(self.handle, 50)
        event = self.event()
        self.assertEqual(event['status'], 'exited_before_complete_sample')
        self.assertEqual(event['wait_result'], 'WAIT_OBJECT_0')
        self.assertTrue(event['exit_confirmed'])
        self.assertEqual(event['same_handle_times']['creation_filetime'], 123)
        self.assertIsNone(event['image_path'])
        self.assertIsNone(event['memory_observation'])
        self.assertFalse(event['lifetime_memory_peak_known'])
        self.assertEqual(event['original_winerror'], 5)
        self.assertIn('PermissionError', event['original_traceback'])

    def test_live_process_timeout_keeps_original_failure(self):
        self.job.api.exited.return_value = False
        self.assert_original_failure()
        self.assertEqual(self.event()['status'], 'still_active_after_bounded_wait')
        self.assertEqual(self.event()['wait_result'], 'WAIT_TIMEOUT')
        self.assertFalse(self.event()['exit_confirmed'])

    def test_wait_api_failure_cannot_replace_original_failure(self):
        self.job.api.exited.side_effect = OSError('WAIT_FAILED control')
        self.assert_original_failure()
        self.assertEqual(self.event()['status'], 'confirmation_failed')
        self.assertIn('WAIT_FAILED control', self.event()['confirmation_errors'][0])

    def test_missing_creation_identity_does_not_wait_or_admit(self):
        self.job.api.times.return_value = {'creation_filetime': 0}
        self.assert_original_failure()
        self.job.api.exited.assert_not_called()

    def test_times_api_failure_cannot_replace_original_failure(self):
        self.job.api.times.side_effect = OSError('GetProcessTimes control')
        self.assert_original_failure()
        self.job.api.exited.assert_not_called()
        self.assertIn('GetProcessTimes control', self.event()['confirmation_errors'][0])

    def test_exhausted_budget_does_not_wait(self):
        self.assert_original_failure(deadline=10.0)
        self.job.api.exited.assert_not_called()
        self.assertEqual(self.event()['wait_requested_ms'], 0)

    def test_wait_is_clipped_to_remaining_stage_budget(self):
        self.invoke(deadline=10.025)
        handle, timeout = self.job.api.exited.call_args.args
        self.assertIs(handle, self.handle)
        self.assertGreater(timeout, 0)
        self.assertLessEqual(timeout, 25)

    def test_positive_exit_after_deadline_is_not_admitted(self):
        with patch('owned_job.time.monotonic', side_effect=[10.0, 10.0, 10.06, 10.06]):
            with self.assertRaises(PermissionError) as observed:
                try:
                    raise self.primary
                except OSError as error:
                    self.job.confirm_image_query_exit(self.handle, 42, error, 10.05)
        self.assertIs(observed.exception, self.primary)
        self.assertTrue(self.event()['exit_confirmed'])
        self.assertEqual(self.event()['status'], 'confirmation_failed')
        self.assertIn('deadline', self.event()['confirmation_errors'][0])


if __name__ == '__main__':
    unittest.main()
