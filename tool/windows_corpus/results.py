"""Strict parsing and descriptive summaries; no timing threshold turns this into a product gate."""
import json
import math
import re
from collections import Counter, defaultdict
from pathlib import Path

TEST_NAME = 'api::search_engine::corpus_performance::measure_corpus'
CASES = [(q, order, 0, 0) for q in ('שבת', 'אמר', 'תורה', 'קריאת שמע', 'פיקוח נפש', 'רמבם')
         for order in ('catalogue', 'relevance')]
CASES += [('שבת', 'catalogue', group, offset) for group in (1, 2) for offset in (0, 100)]
MIXED_CASES = CASES[:4]
FINGERPRINT_FIELDS = ('total', 'groups', 'hits', 'truncated', 'digest',
                      'identity_digest', 'text_digest', 'highlight_digest')


def key(row):
    return row['query'], row['order'], row['grouping'], row['offset']


def fingerprint(row):
    return tuple(row[field] for field in FINGERPRINT_FIELDS)


def read_jsonl(path):
    content = Path(path).read_text(encoding='utf-8')
    if content and not content.endswith('\n'):
        raise AssertionError('Incomplete JSONL record retained; not accepted.')
    return [json.loads(line) for line in content.splitlines() if line.strip()]


def overlap_indices(stream_count, witness):
    if witness is None:
        return []
    assert witness['size_bytes'] > 0
    completed = witness['completed_stream_records_after_observation']
    assert isinstance(completed, int) and completed >= 0
    # A record being built/written at observation time may finish afterwards.
    # Skip it too. The final stream may outlive the indexing thread.
    return list(range(completed + 1, max(completed + 1, stream_count - 1)))


def validate(directory, mode, samples, witness=None, expected=None):
    directory = Path(directory)
    process = json.loads((directory / 'process.json').read_text())
    assert process['exit_code'] == 0 and not process['terminated']
    assert process['assigned_before_resume'] and process['owned_job_empty']
    assert not process['cleanup_errors'] and process['natural_exit']
    text = (directory / 'stdout.log').read_text(encoding='utf-8', errors='strict')
    assert len(re.findall(r'^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out;', text, re.M)) == 1
    assert TEST_NAME in text
    rows = read_jsonl(directory / 'records.jsonl')
    # Engines since #106 lead with one build/machine/index manifest; older ones have none.
    manifests = [row for row in rows if row['kind'] == 'manifest']
    assert len(manifests) <= 1 and (not manifests or rows[0] is manifests[0])
    rows = rows[len(manifests):]
    assert rows and rows[0]['kind'] == 'setup'
    assert sum(row['kind'] == 'setup' for row in rows) == 1
    setup = rows[0]
    streams = [row for row in rows if row['kind'] == 'stream']
    kinds = Counter(row['kind'] for row in rows)
    allowed = {'setup', 'stream'} if mode == 'search' else {'setup', 'indexing_diagnostics', 'build' if mode == 'build' else 'index'} | ({'stream'} if mode == 'mixed' else set())
    assert set(kinds) <= allowed
    actual_fingerprints = {}
    for row in streams:
        case = key(row)
        assert case in CASES
        for field in ('total_ms',):
            assert isinstance(row[field], (int, float)) and math.isfinite(row[field]) and row[field] >= 0
        assert isinstance(row['hits'], int) and 0 <= row['hits'] <= 100
        assert isinstance(row['truncated'], bool)
        if row['hits']:
            assert isinstance(row['first_ms'], (int, float)) and math.isfinite(row['first_ms'])
            assert 0 <= row['first_ms'] <= row['total_ms']
            assert 0 < row['first_size'] <= row['hits']
        else:
            assert row['first_ms'] is None and row['first_size'] == 0
        stamp = fingerprint(row)
        if case in actual_fingerprints:
            assert actual_fingerprints[case] == stamp, ('within-process result drift', case)
        actual_fingerprints[case] = stamp
        if expected is not None:
            assert expected[case] == stamp, ('cross-run result drift', case)
    diagnostics = None
    stage_result = None
    if mode == 'search':
        assert kinds == {'setup': 1, 'stream': len(CASES) * samples}
        assert [key(row) for row in streams] == [case for case in CASES for _ in range(samples)]
    else:
        assert kinds['indexing_diagnostics'] == 1
        assert rows[-1]['kind'] == 'indexing_diagnostics'
        diagnostics = rows[-1]
        for field in ('buffered_bytes', 'peak_buffered_bytes', 'spilled_bytes',
                      'source_lock_wait_micros', 'source_lock_hold_micros',
                      'source_read_micros', 'prepare_micros'):
            assert isinstance(diagnostics[field], int) and diagnostics[field] >= 0
        assert diagnostics['buffered_bytes'] == 0, 'Preparation buffers were retained at completion.'
        kind = 'build' if mode == 'build' else 'index'
        assert kinds[kind] == 1
        stage_result = next(row for row in rows if row['kind'] == kind)
        assert stage_result['books'] == (225 if mode == 'build' else 4)
        assert isinstance(stage_result['docs'], int) and stage_result['docs'] > 0
        assert math.isfinite(stage_result['total_ms']) and stage_result['total_ms'] > 0
        if mode == 'build':
            assert not streams and setup['docs'] == 0
        elif mode == 'index':
            assert not streams
        else:
            assert [key(row) for row in streams] == [MIXED_CASES[i % 4] for i in range(len(streams))]
    accepted = overlap_indices(len(streams), witness) if mode == 'mixed' else list(range(len(streams)))
    overlap_counts = Counter(key(streams[i]) for i in accepted) if mode == 'mixed' else Counter()
    if mode == 'mixed':
        assert witness is not None, 'No actual preparation-spool witness; thread lifetime alone is insufficient.'
        assert set(overlap_counts) == set(MIXED_CASES) and min(overlap_counts.values()) >= 1, 'No complete four-case overlap sample set.'
    return {'manifest': manifests[0] if manifests else None, 'setup': setup, 'streams': streams, 'accepted_indices': accepted,
            'diagnostics': diagnostics, 'indexing': stage_result,
            'fingerprints': actual_fingerprints,
            'overlap_counts': [{'case': list(k), 'count': v} for k, v in sorted(overlap_counts.items())]}


def statistics(values):
    values = sorted(values)
    assert all(math.isfinite(v) and v >= 0 for v in values)
    n = len(values)
    def percentile(p, minimum):
        return values[math.ceil(n * p) - 1] if n >= minimum else None
    return {'n': n, 'min': values[0] if n else None, 'median': percentile(0.5, 1),
            'mean': sum(values) / n if n else None, 'max': values[-1] if n else None,
            'p95': percentile(0.95, 20), 'p99': percentile(0.99, 100),
            'quantile_method': 'nearest_rank_descriptive',
            'p95_min_samples': 20, 'p99_min_samples': 100,
            'confidence_or_slo_claim': False}


def summarize(stages):
    cells = defaultdict(lambda: {'first_ms': [], 'total_ms': [], 'launches': set()})
    resources = []
    for stage in stages:
        if not stage.get('measured'):
            continue
        resources.append({k: stage.get(k) for k in
                          ('name', 'round', 'mode', 'economy', 'elapsed_seconds', 'resource_summary', 'indexing', 'diagnostics', 'overlap_counts')})
        seen = Counter()
        accepted = set(stage['accepted_indices'])
        for i, row in enumerate(stage['streams']):
            case = key(row)
            cache_class = 'first_in_process' if seen[case] == 0 else 'subsequent_in_process'
            seen[case] += 1
            if i not in accepted:
                continue
            for classification in ('all_accepted', cache_class):
                cell = cells[(stage['mode'], stage['economy'], case, classification)]
                if row['first_ms'] is not None:
                    cell['first_ms'].append(row['first_ms'])
                cell['total_ms'].append(row['total_ms'])
                cell['launches'].add(stage['round'])
    return {'cells': [
        {'scenario': mode, 'economy': economy, 'case': list(case), 'cache_class': cache_class,
         'round_count': len(data['launches']),
         'first_result_ms': statistics(data['first_ms']),
         'complete_stream_ms': statistics(data['total_ms'])}
        for (mode, economy, case, cache_class), data in sorted(cells.items())],
        'resources_and_indexing_by_launch': resources,
        'limits': ['Standalone engine callback and process memory; not Flutter paint or app RSS.',
                   'Same warmed OS/index cache, fresh process per launch; no disk-cold claim.',
                   'Mixed samples start after a nonzero preparation-spool witness and precede thread completion; no claim of continuously running CPU work.',
                   'Memory is sampled every 100 ms; OS working-set high-water observations are separately named.',
                   'Only normal/economy comparison on this revision; no historical speedup or latency SLO.']}
