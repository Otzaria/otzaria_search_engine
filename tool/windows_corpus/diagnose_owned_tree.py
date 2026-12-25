"""Real-handle controls with explicit test-only errors; never invokes a benchmark."""
import json
import ntpath
import sys
import time

import run as benchmark


class ControlledImageFailureApi:
    """Delegate all Win32 calls; inject one marked error after a real image query."""
    def __init__(self, actual, ready, release, release_before_error):
        self.actual = actual
        self.ready, self.release = ready, release
        self.release_before_error = release_before_error
        self.root_creation = None
        self.root_image = None
        self.root_seen = None
        self.error = None
        self.observation = {'failure_injected_by_diagnostic': True,
                            'operating_system_image_query_failure_claimed': False,
                            'injected': False}

    def __getattr__(self, name):
        return getattr(self.actual, name)

    def image(self, handle):
        image = self.actual.image(handle)
        creation = self.actual.times(handle)['creation_filetime']
        if self.root_creation is None:
            # The constructor queries its suspended root before assigning/resuming.
            self.root_creation, self.root_image = creation, image
            self.root_seen = time.monotonic()
        elif (creation == self.root_creation and self.error is None
              and self.ready.is_file() and time.monotonic() - self.root_seen >= 0.25):
            assert image == self.root_image
            assert not self.actual.exited(handle), 'Controlled process exited before injection.'
            self.error = PermissionError(13, 'CONTROLLED image-query failure; injected by diagnostic only')
            self.error.winerror = 5
            self.observation.update({'injected': True, 'same_handle_creation_filetime': creation,
                                     'actual_image_query_succeeded_before_injection': image,
                                     'same_handle_live_before_injection': True,
                                     'ready_content': self.ready.read_text(encoding='utf-8'),
                                     'release_before_error': self.release_before_error})
            assert self.observation['ready_content'] == 'ready\n'
            if self.release_before_error:
                self.release.write_text('release\n', encoding='utf-8')
            raise self.error
        return image


def verify_observations(runner, row, explicit_child):
    process = row['process']
    assert process['natural_exit'] and process['exit_code'] == 0
    assert not process['terminated'] and process['owned_job_empty']
    assert not process['cleanup_errors'] and process['assigned_before_resume']
    assert process['resume_previous_suspend_count'] == 1
    root = (process['pid'], process['creation_filetime'])
    root_image = ntpath.normcase(ntpath.normpath(process['image_path']))
    assert root_image == ntpath.normcase(ntpath.normpath(sys.executable))
    samples = [json.loads(line) for line in
               (runner.output / row['name'] / 'resources.jsonl').read_text(encoding='utf-8').splitlines()]
    assert samples
    identities = {}
    for sample in samples:
        for item in sample['processes']:
            identity = (item['pid'], item['creation_filetime'])
            assert all(isinstance(value, int) and value > 0 for value in identity)
            assert item['in_owned_job'] is True
            assert isinstance(item['image_path'], str) and ntpath.isabs(item['image_path'])
            image = ntpath.normcase(ntpath.normpath(item['image_path']))
            record = identities.setdefault(identity, {'pid': identity[0], 'creation_filetime': identity[1],
                'image_path': item['image_path'], 'sample_count': 0,
                'first_elapsed_seconds': sample['elapsed_seconds'],
                'sampled_working_set_peak_bytes': 0, 'sampled_private_peak_bytes': 0})
            assert image == ntpath.normcase(ntpath.normpath(record['image_path']))
            record['sample_count'] += 1
            record['last_elapsed_seconds'] = sample['elapsed_seconds']
            record['sampled_working_set_peak_bytes'] = max(record['sampled_working_set_peak_bytes'], item['working_set_bytes'])
            record['sampled_private_peak_bytes'] = max(record['sampled_private_peak_bytes'], item['private_bytes'])
    assert root in identities and identities[root]['sample_count'] >= 2
    assert ntpath.normcase(ntpath.normpath(identities[root]['image_path'])) == root_image
    if explicit_child:
        assert any(identity != root and ntpath.normcase(ntpath.normpath(item['image_path'])) == root_image
                   for identity, item in identities.items()), 'The explicitly launched child was not sampled.'
    result = {'name': row['name'], 'root_identity': list(root),
              'explicit_child_control': explicit_child, 'identities': list(identities.values()),
              'no_child_exclusion': True, 'child_role_not_inferred': True,
              'benchmark_measurement_credit': False}
    benchmark.write_json(runner.output / row['name'] / 'identity-summary.json', result)
    return result


def controlled_exit(runner, positive):
    name = 'controlled-natural-exit' if positive else 'controlled-still-live'
    directory = runner.work / name
    directory.mkdir(exist_ok=False)
    ready, release = directory / 'ready.txt', directory / 'release.txt'
    assert not ready.exists() and not release.exists()
    program = '\n'.join([
        'import pathlib, sys, time',
        'ready, release = (pathlib.Path(value) for value in sys.argv[1:])',
        'ready.write_text("ready\\n", encoding="utf-8")',
        'deadline = time.monotonic() + 10',
        'while not release.is_file() and time.monotonic() < deadline:',
        '    time.sleep(0.001)',
        'assert release.read_text(encoding="utf-8") == "release\\n"',
        'print("controlled-child-natural-exit")',
    ])
    actual_api = runner.api
    probe = ControlledImageFailureApi(actual_api, ready, release, positive)
    caught = None
    runner.api = probe
    try:
        try:
            runner.command(name, [sys.executable, '-c', program, str(ready), str(release)], 20)
        except BaseException as error:
            caught = error
    finally:
        runner.api = actual_api
    if caught is not None and (positive or caught is not probe.error):
        raise caught
    row = runner.manifest['stages'][-1]
    assert row['name'] == name
    row['injected_image_query_control'] = probe.observation
    runner.save()
    assert probe.observation['injected'], 'Control did not inject its marked error.'
    process = row['process']
    assert process['owned_job_empty'] and not process['cleanup_errors'] and row['source_guard_after'] is True
    assert process['creation_filetime'] == probe.root_creation
    events = process.get('image_query_exit_events', [])
    assert len(events) == 1
    event = events[0]
    assert event['pid'] == process['pid'] and event['same_handle_times']['creation_filetime'] == probe.root_creation
    assert event['operation'] == 'QueryFullProcessImageNameW' and event['in_owned_job'] is True
    assert event['original_winerror'] == 5 and 'CONTROLLED' in event['original_error']
    assert 'CONTROLLED' in event['original_traceback'] and not event['confirmation_errors']
    assert event['wait_requested_ms'] == 50
    assert event['image_path'] is None and event['memory_observation'] is None
    assert event['lifetime_memory_peak_known'] is False
    samples = [json.loads(line) for line in
               (runner.output / name / 'resources.jsonl').read_text(encoding='utf-8').splitlines()]
    if positive:
        assert event['exit_confirmed'] is True and event['wait_result'] == 'WAIT_OBJECT_0'
        assert event['status'] == 'exited_before_complete_sample'
        observations = verify_observations(runner, row, False)
        assert (runner.output / name / 'stdout.log').read_text(encoding='utf-8').strip() == 'controlled-child-natural-exit'
        assert [item for sample in samples for item in sample['image_query_exit_events']] == events
        assert sum(sample['image_and_memory_sample_gaps'] for sample in samples) == 1
        assert row['sampling_coverage']['exit_confirmed_incomplete_samples'] == 1
    else:
        assert caught is probe.error, 'The still-live control must preserve the injected primary.'
        assert event['exit_confirmed'] is False and event['wait_result'] == 'WAIT_TIMEOUT'
        assert event['status'] == 'still_active_after_bounded_wait'
        assert process['natural_exit'] is False and process['terminated'] is True
        assert process['pid'] in process['before_cleanup_pids']
        assert row['sampling_coverage']['exit_confirmed_incomplete_samples'] == 0
        assert all(not sample['image_query_exit_events'] for sample in samples)
        assert row['failure'] and row['failure_traceback']
        observations = None
        row['expected_still_live_rejection_control_passed'] = True
    row['real_handle_injected_error_control_passed'] = True
    runner.save()
    return {'name': name, 'positive_natural_exit': positive, 'passed': True,
            'injection': probe.observation, 'event': event,
            'sampled_root_observations': observations,
            'operating_system_generated_error_claimed': False,
            'benchmark_measurement_credit': False}


def main():
    # Reuse the reviewed command/Job/guard implementation with a short total limit.
    # Runner.run, prepare_data, build and phase are never called by this entry point.
    benchmark.TOTAL_SECONDS, benchmark.CLEANUP_SECONDS = 120, 30
    runner = None
    failure = None
    try:
        runner = benchmark.Runner()
        runner.manifest.update({'diagnostic_only': True, 'diagnostic_complete': False,
                                'complete': False, 'benchmark_measurement_credit': False,
                                'sdk_or_corpus_work_allowed': False})
        runner.save()
        observations = [controlled_exit(runner, True), controlled_exit(runner, False)]
        runner.manifest['diagnostic_contract'] = {
            'controls': 2, 'stage_seconds_each': 20, 'image_query_exit_wait_cap_ms': 50,
            'test_only_image_error_injection': True,
            'actual_Windows_handle_job_times_and_wait': True,
            'positive_natural_exit_and_negative_still_live_rejection_required': True,
            'v8_churn_is_retained_historical_evidence_not_replayed': True,
            'image_query_error_admitted_only_after_same_handle_exit': True,
            'active_process_image_query_failure_is_fatal': True,
            'missing_image_and_memory_are_explicit_gaps_not_zeroes': True,
            'passing_diagnostic_does_not_explain_prior_permission_error': True}
        runner.resource_guard()
        runner.manifest['identity_observations'] = observations
        runner.manifest['diagnostic_complete'] = True
    except BaseException as error:
        failure = error
        if runner is not None:
            runner.manifest['failure'] = repr(error)
            runner.manifest['diagnostic_complete'] = False
        else:
            output = benchmark.HARNESS_ROOT / 'measurement-output'
            try:
                output.mkdir(exist_ok=True)
                benchmark.write_json(output / 'preflight-failure.json',
                                     {'at': benchmark.utc(), 'failure': repr(error),
                                      'complete': False, 'diagnostic_only': True})
            except BaseException as save_error:
                print('Diagnostic preflight receipt error: ' + repr(save_error), file=sys.stderr)
    finally:
        if runner is not None:
            try:
                runner.source_guard()
                runner.manifest['final_source_guard'] = True
                runner.manifest['all_owned_jobs_empty'] = all(
                    row.get('process', {}).get('owned_job_empty', False) for row in runner.manifest['stages'])
                assert runner.manifest['all_owned_jobs_empty']
                assert time.monotonic() < runner.deadline, 'Diagnostic exceeded its total 120-second budget.'
            except BaseException as error:
                runner.manifest['diagnostic_complete'] = False
                runner.manifest['finalization_errors'].append(repr(error))
                failure = failure or error
            runner.manifest['finished_at'] = benchmark.utc()
            runner.manifest['elapsed_seconds'] = time.monotonic() - runner.started
            try:
                runner.save()
                def final_guard():
                    if time.monotonic() >= runner.deadline:
                        raise TimeoutError('Diagnostic inventory exceeded the total 120-second budget.')
                inventory = {str(path.relative_to(runner.output)):
                             {'size': path.stat().st_size, 'sha256': benchmark.sha(path, final_guard)}
                             for path in runner.output.rglob('*') if path.is_file()}
                benchmark.write_json(runner.output / 'artifact-inventory.json', inventory)
                final_guard()
            except BaseException as error:
                runner.manifest['diagnostic_complete'] = False
                runner.manifest['finalization_errors'].append(repr(error))
                failure = failure or error
                try:
                    runner.save()
                except BaseException:
                    pass
    if failure is not None:
        print(repr(failure), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
