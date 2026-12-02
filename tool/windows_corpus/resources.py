"""Keep exact-root memory separate from the complete sampled, owned Job sum."""
import math
import ntpath


def normalized_image(value):
    assert isinstance(value, str) and value and '\x00' not in value
    assert ntpath.isabs(value), 'Process image identity must be absolute.'
    return ntpath.normcase(ntpath.normpath(value))


def summarize_owned_tree(samples, process, expected_executable):
    assert process['assigned_before_resume'] and process['resume_previous_suspend_count'] == 1
    assert process['natural_exit'] and process['exit_code'] == 0
    assert not process['terminated'] and process['owned_job_empty']
    assert not process['cleanup_errors']
    expected = normalized_image(expected_executable)
    assert normalized_image(process['executable']) == expected
    assert normalized_image(process['image_path']) == expected
    root = (process['pid'], process['creation_filetime'])
    assert all(type(value) is int and value > 0 for value in root)
    assert samples, 'No owned process observations were retained.'
    identities, root_samples = {}, []
    tree_working_set, tree_private = [], []
    last_elapsed = -1.0
    for sample in samples:
        elapsed = sample['elapsed_seconds']
        assert isinstance(elapsed, (int, float)) and math.isfinite(elapsed)
        assert elapsed >= 0 and elapsed > last_elapsed
        last_elapsed = elapsed
        seen = set()
        for item in sample['processes']:
            identity = (item['pid'], item['creation_filetime'])
            assert all(type(value) is int and value > 0 for value in identity)
            assert item['pid'] not in seen, 'Duplicate sampled PID would double-count memory.'
            seen.add(item['pid'])
            assert item['in_owned_job'] is True, 'A memory observation lacks exact Job membership.'
            image = normalized_image(item['image_path'])
            for field in ('working_set_bytes', 'private_bytes', 'os_peak_working_set_bytes'):
                assert type(item[field]) is int and item[field] >= 0
            record = identities.setdefault(identity, {'pid': identity[0], 'creation_filetime': identity[1],
                'image_path': item['image_path'], 'root': identity == root, 'sample_count': 0,
                'first_elapsed_seconds': elapsed, 'sampled_working_set_peak_bytes': 0,
                'sampled_private_peak_bytes': 0, 'observed_os_peak_working_set_bytes': 0})
            assert image == normalized_image(record['image_path']), 'An observed process identity changed images.'
            record['sample_count'] += 1
            record['last_elapsed_seconds'] = elapsed
            record['sampled_working_set_peak_bytes'] = max(record['sampled_working_set_peak_bytes'], item['working_set_bytes'])
            record['sampled_private_peak_bytes'] = max(record['sampled_private_peak_bytes'], item['private_bytes'])
            record['observed_os_peak_working_set_bytes'] = max(record['observed_os_peak_working_set_bytes'], item['os_peak_working_set_bytes'])
            if item['pid'] == root[0]:
                assert identity == root, 'The sampled root creation identity differs from the retained handle.'
            if identity == root:
                assert image == expected, 'The sampled root image differs from the measured executable.'
                root_samples.append(item)
        # Include every sampled member. Shared working-set pages can be counted
        # in more than one process; this is a sum, not unique physical memory.
        tree_working_set.append(sum(item['working_set_bytes'] for item in sample['processes']))
        tree_private.append(sum(item['private_bytes'] for item in sample['processes']))
    assert root_samples, 'The exact root was not sampled.'
    return {
        'process_inventory': list(identities.values()),
        'memory_scope': {'root': 'exact requested executable, PID and creation FILETIME',
                         'whole_job': 'sum of all sampled Job members; shared resident pages may be counted more than once',
                         'children_excluded': False, 'child_roles_inferred': False,
                         'short_lived_processes_may_escape_sampling': True},
        'resource_summary': {
            'sampled_root_working_set_peak_bytes': max(item['working_set_bytes'] for item in root_samples),
            'sampled_root_private_peak_bytes': max(item['private_bytes'] for item in root_samples),
            'observed_root_os_peak_working_set_bytes': max(item['os_peak_working_set_bytes'] for item in root_samples),
            'root_sample_count': len(root_samples),
            'observed_process_identity_count': len(identities),
            'sampled_tree_working_set_peak_bytes': max(tree_working_set),
            'sampled_tree_private_peak_bytes': max(tree_private),
        },
    }
