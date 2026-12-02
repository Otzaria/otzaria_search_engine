"""Short child-churn diagnostic only; never invokes Rust, data setup, or measurement."""
import json
import ntpath
import sys
import time

import run as benchmark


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
        # Eight bounded waves, with six short children per wave. The final child
        # in each wave lives long enough to be sampled while siblings exit.
        program = '\n'.join([
            'import subprocess, sys, time',
            'for wave in range(8):',
            '    children = [subprocess.Popen([sys.executable, "-c", "import time; time.sleep(" + str(0.005 if n < 5 else 0.25) + ")"]) for n in range(6)]',
            '    for child in children:',
            '        assert child.wait() == 0',
            '    time.sleep(0.025)',
            'print("child-churn-48-natural-exits")',
            'time.sleep(0.3)',
        ])
        row = runner.command('identity-child-churn', [sys.executable, '-c', program], 30)
        observations = [verify_observations(runner, row, True)]
        assert (runner.output / row['name'] / 'stdout.log').read_text(encoding='utf-8').strip() == 'child-churn-48-natural-exits'
        events = row['process'].get('image_query_exit_events', [])
        runner.manifest['image_query_exit_recovery_observed'] = bool(events)
        assert events, 'Churn finished without exercising image-query exit confirmation; diagnostic is inconclusive.'
        for event in events:
            assert event['operation'] == 'QueryFullProcessImageNameW'
            assert event['in_owned_job'] is True and event['exit_confirmed'] is True
            assert event['status'] == 'exited_before_complete_sample'
            assert event['wait_result'] == 'WAIT_OBJECT_0' and 0 < event['wait_requested_ms'] <= 50
            assert event['same_handle_times']['creation_filetime'] > 0
            assert event['original_error'] and event['original_traceback'] and not event['confirmation_errors']
            assert event['image_path'] is None and event['memory_observation'] is None
            assert event['lifetime_memory_peak_known'] is False
        samples = [json.loads(line) for line in
                   (runner.output / row['name'] / 'resources.jsonl').read_text(encoding='utf-8').splitlines()]
        assert [event for sample in samples for event in sample['image_query_exit_events']] == events
        assert sum(sample['image_and_memory_sample_gaps'] for sample in samples) == len(events)
        assert row['sampling_coverage']['exit_confirmed_incomplete_samples'] == len(events)
        runner.manifest['diagnostic_contract'] = {
            'waves': 8, 'children_per_wave': 6, 'explicit_children_total': 48,
            'stage_seconds': 30, 'image_query_exit_wait_cap_ms': 50,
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
            output = benchmark.ROOT / 'measurement-output'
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
