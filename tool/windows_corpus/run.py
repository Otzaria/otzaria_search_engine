"""An isolated, bounded Windows Release measurement of unchanged engine ee0555."""
import datetime
import hashlib
import io
import json
import os
import platform
import shutil
import sqlite3
import subprocess
import sys
import time
import traceback
import urllib.request
import uuid
from pathlib import Path

from results import CASES, TEST_NAME, summarize, validate
from resources import normalized_image, summarize_owned_tree

HARNESS_ROOT = Path(__file__).resolve().parents[2]
# The report branch can advance without changing the historical engine under test.
# The manual workflow checks out BASE into this separate, private source directory.
ROOT = HARNESS_ROOT / 'measurement-source'
BASE = 'ee0555d14522fdf836cfd0aed52368aea6f6955c'
TOTAL_SECONDS, CLEANUP_SECONDS = 5400, 120
FLOOR_DISK, FLOOR_MEMORY = 3 << 30, 2 << 30
RUST = '1.99.0-x86_64-pc-windows-msvc'
RELEASE = 'https://github.com/Otzaria/SeforimLibrary/releases/download/v41-20261126162443/'
PARTS = [
    ('seforim-schema7.db.zst.part-000', 1992294400, '9ab3a8f4a98a573feec412333abc748a264d6c5f417ea06790a643165c2a45f2'),
    ('seforim-schema7.db.zst.part-001', 132010956, 'ae0cd413f8d657cb371f139e17027a22cc24b5c0ebc0077a72839cfb4aa691b0'),
]
COMPRESSED_SHA = 'f768b8f871d51b3f97eac3a0c508a4d4b11f8620c42a2d5dc30da839ecd954ec'
WHEEL_URL = 'https://files.pythonhosted.org/packages/d9/82/b9c06c870f3bd8767c201f1edbdf9e8dc34be5b0fbc5682c4f80fe948475/zstandard-0.25.0-cp313-cp313-win_amd64.whl'
WHEEL_SHA = '1f830a0dac88719af0ae43b8b2d6aef487d437036468ef3c2ea59c51f9d55fd5'


def utc():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def write_json(path, data):
    temporary = path.with_suffix(path.suffix + '.tmp')
    temporary.write_text(json.dumps(data, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    temporary.replace(path)


def sha(path, guard=None):
    digest = hashlib.sha256()
    with open(path, 'rb') as stream:
        for block in iter(lambda: stream.read(1 << 20), b''):
            if guard is not None:
                guard()
            digest.update(block)
    return digest.hexdigest()


class JoinedParts(io.RawIOBase):
    def __init__(self, paths):
        self.paths = iter(paths)
        self.current = None

    def readable(self):
        return True

    def readinto(self, target):
        while True:
            if self.current is None:
                try:
                    self.current = open(next(self.paths), 'rb')
                except StopIteration:
                    return 0
            count = self.current.readinto(target)
            if count:
                return count
            self.current.close()
            self.current = None

    def close(self):
        if self.current is not None:
            self.current.close()
        super().close()


class Runner:
    def __init__(self):
        from owned_job import WindowsApi
        if sys.flags.optimize:
            raise RuntimeError('Measurement acceptance assertions must be enabled.')
        assert os.name == 'nt' and platform.machine().lower() in ('amd64', 'x86_64')
        assert sys.version_info[:2] == (3, 13)
        self.api = WindowsApi()
        self.started = time.monotonic()
        self.deadline = self.started + TOTAL_SECONDS
        self.output = HARNESS_ROOT / 'measurement-output'
        self.output.mkdir(exist_ok=False)
        temporary_root = Path(os.environ['RUNNER_TEMP']).resolve()
        self.work = temporary_root / ('otzaria-2996-' + uuid.uuid4().hex)
        self.work.mkdir(exist_ok=False)
        assert self.work.resolve().parent == temporary_root
        self.index = self.work / 'index'
        self.data = self.work / 'data'
        self.data.mkdir()
        self.environment = os.environ.copy()
        for name in list(self.environment):
            if name.startswith(('OTZARIA_PERF_', 'CARGO_PROFILE_RELEASE_', 'RUSTFLAGS')) or name == 'RAYON_NUM_THREADS':
                self.environment.pop(name)
        for name, relative in [('CARGO_HOME', 'cargo-home'), ('CARGO_TARGET_DIR', 'target'),
                               ('RUSTUP_HOME', 'rustup-home'), ('TMP', 'temp'), ('TEMP', 'temp')]:
            destination = self.work / relative
            destination.mkdir(exist_ok=True)
            self.environment[name] = str(destination)
        self.environment.update({'CARGO_NET_GIT_FETCH_WITH_CLI': 'true', 'CARGO_BUILD_JOBS': '2',
                                 'RUST_BACKTRACE': '1', 'PYTHONDONTWRITEBYTECODE': '1'})
        self.manifest = {'schema_version': 1, 'started_at': utc(), 'base': BASE,
                         'controller_limit_seconds': TOTAL_SECONDS,
                         'cleanup_reserve_seconds': CLEANUP_SECONDS,
                         'benchmark_only': True, 'complete': False, 'stages': [],
                         'failure': None, 'finalization_errors': [],
                         'work': str(self.work), 'source_root': str(ROOT),
                         'harness_root': str(HARNESS_ROOT),
                         'sample_interval_seconds': 0.1,
                         'host': {'platform': platform.platform(), 'machine': platform.machine(),
                                  'python': sys.version, 'cpu_logical': os.cpu_count(),
                                  'memory': self.api.memory(),
                                  'runner_image_os': os.environ.get('ImageOS'),
                                  'runner_image_version': os.environ.get('ImageVersion'),
                                  'run_id': os.environ.get('GITHUB_RUN_ID'),
                                  'run_attempt': os.environ.get('GITHUB_RUN_ATTEMPT'),
                                  'github_sha': os.environ.get('GITHUB_SHA')}}
        self.expected_fingerprints = None
        self.expected_setup = None
        self.index_docs = None
        self.stress_docs = None
        self.binary = None
        self.source_pins = json.loads((Path(__file__).parent / 'source-pins.json').read_text())
        assert self.source_pins['base'] == BASE
        self.save()
        self.source_guard()
        assert shutil.disk_usage(self.work).free >= 16 << 30, 'Initial disk margin below 16 GiB.'
        self.resource_guard()
        self.manifest['measurement_tool_hashes'] = {str(p.relative_to(HARNESS_ROOT)): sha(p)
                                                   for p in Path(__file__).parent.iterdir() if p.is_file()}
        self.manifest['workflow_path'] = '.github/workflows/windows-corpus-benchmark.yml'
        self.manifest['workflow_sha256'] = sha(HARNESS_ROOT / self.manifest['workflow_path'])
        self.manifest['head'] = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=HARNESS_ROOT, text=True, timeout=10).strip()
        assert self.manifest['head'] == os.environ['GITHUB_SHA']
        self.manifest['engine_checkout_head'] = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True, timeout=10).strip()
        assert self.manifest['engine_checkout_head'] == BASE
        self.manifest['source_pins_sha256'] = sha(Path(__file__).parent / 'source-pins.json')
        self.save()

    def save(self):
        write_json(self.output / 'manifest.json', self.manifest)

    def source_guard(self):
        assert ROOT.is_dir() and not ROOT.is_symlink(), 'Missing or redirected pinned engine checkout.'
        for name, expected in self.source_pins['files'].items():
            path = ROOT / name
            assert path.is_file() and not path.is_symlink(), ('Source missing/type drift', name)
            assert sha(path) == expected, ('Source drift', name)

    def resource_guard(self, extra_deadline=None):
        now = time.monotonic()
        if now >= self.deadline - CLEANUP_SECONDS or (extra_deadline and now >= extra_deadline):
            raise TimeoutError('Bounded execution deadline reached.')
        disk = shutil.disk_usage(self.work).free
        memory = self.api.memory()['available_physical_bytes']
        assert disk >= FLOOR_DISK, ('Disk floor', disk)
        assert memory >= FLOOR_MEMORY, ('Available-memory floor', memory)
        return {'free_disk_bytes': disk, 'available_physical_bytes': memory}

    def command(self, name, argv, cap, env=None, measurement=None, expected_timeout=False,
                close_build_descendants=False):
        from owned_job import OwnedJob
        if close_build_descendants:
            assert name in ('owned-build-cleanup-control', 'build-release')
            assert measurement is None and not expected_timeout
        self.source_guard()
        self.resource_guard()
        directory = self.output / name
        row = {'name': name, 'argv': list(argv), 'cap_seconds': cap,
               'started_at': utc(), 'measured': False}
        self.manifest['stages'].append(row)
        self.save()
        job = None
        primary = None
        witness = None
        resources = []
        clock = time.monotonic()
        try:
            job = OwnedJob(self.api, argv, ROOT, env or self.environment, directory)
            with (directory / 'resources.jsonl').open('w', encoding='utf-8') as output:
                while not job.exited():
                    elapsed = time.monotonic() - clock
                    if elapsed >= cap:
                        raise TimeoutError('Stage exceeded its declared cap.')
                    guard = self.resource_guard()
                    gap_start = len(job.record.get('image_query_exit_events', []))
                    processes = job.sample(min(clock + cap, self.deadline - CLEANUP_SECONDS))
                    gaps = job.record.get('image_query_exit_events', [])[gap_start:]
                    sample = {'elapsed_seconds': elapsed, 'at': utc(), **guard, 'processes': processes,
                              'image_query_exit_events': gaps,
                              'image_and_memory_sample_gaps': len(gaps)}
                    output.write(json.dumps(sample) + '\n')
                    output.flush()
                    resources.append(sample)
                    if measurement and measurement['mode'] == 'mixed' and witness is None:
                        for path in self.index.glob('.otzaria-prepare-*'):
                            try:
                                stat = path.stat()
                            except FileNotFoundError:
                                continue
                            if not path.is_file() or path.is_symlink() or stat.st_size <= 0:
                                continue
                            # Observe actual nonzero preparation first, then count complete records.
                            completed = []
                            records = directory / 'records.jsonl'
                            if records.exists():
                                content = records.read_bytes()
                                complete = content[:content.rfind(b'\n') + 1]
                                completed = [json.loads(line) for line in complete.splitlines()]
                            witness = {'path': str(path), 'size_bytes': stat.st_size,
                                       'observed_at': utc(), 'elapsed_seconds': time.monotonic() - clock,
                                       'completed_stream_records_after_observation': sum(x['kind'] == 'stream' for x in completed),
                                       'source': 'indexing_buffers::temporary_file / TextBuffer or DocumentSpool',
                                       'continuous_cpu_overlap_claim': False}
                            write_json(directory / 'preparation-start-witness.json', witness)
                            break
                    time.sleep(0.1)
            if time.monotonic() - clock >= cap:
                raise TimeoutError('Stage exceeded its declared cap.')
            self.resource_guard()
            job.record['exit_code'] = job.exit_code()
            job.record['natural_exit'] = True
            # Every measurement requires natural completion of its entire Job.
            # Build setup may explicitly close still-owned helpers after success.
            until = time.monotonic() + 5
            while job.pids() and time.monotonic() < until:
                time.sleep(0.05)
            remaining = job.pids()
            if remaining:
                assert close_build_descendants, 'Owned descendants outlived the root process.'
                assert job.record['exit_code'] == 0
                if name == 'build-release':
                    # Cargo must have reported its successful executable before
                    # deliberate setup cleanup; no daemon identity is assumed.
                    row['cargo_executable_before_cleanup'] = str(self.release_artifact(directory))
                row['post_root_owned_processes'] = job.sample(min(clock + cap, self.deadline - CLEANUP_SECONDS))
                row['completion_policy'] = 'natural_root_then_owned_build_cleanup'
            if time.monotonic() - clock >= cap:
                raise TimeoutError('Stage exceeded its declared cap.')
            self.resource_guard()
            assert job.record['exit_code'] == 0, ('Child command failed', job.record['exit_code'])
            if expected_timeout:
                raise AssertionError('Cleanup control exited naturally instead of exercising the timeout.')
        except BaseException as error:
            primary = error
            row['failure'] = repr(error)
            row['failure_traceback'] = traceback.format_exc()
            if job is not None:
                try:
                    job.record['natural_exit'] = job.exited()
                    job.record['exit_code'] = job.exit_code() if job.exited() else None
                except BaseException as observation_error:
                    row['exit_observation_error'] = repr(observation_error)
        finally:
            if job is not None:
                job.cleanup()
                row['process'] = job.record
                image_events = job.record.get('image_query_exit_events', [])
                confirmed = [event for event in image_events
                             if event['status'] == 'exited_before_complete_sample']
                row['sampling_coverage'] = {
                    'image_query_failure_events': len(image_events),
                    'exit_confirmed_incomplete_samples': len(confirmed),
                    'exit_confirmed_process_identities': len({
                        (event['pid'], event['same_handle_times']['creation_filetime'])
                        for event in confirmed}),
                    'total_exit_confirmation_wait_seconds': sum(
                        event.get('wait_elapsed_seconds', 0) for event in image_events),
                    'missing_memory_not_imputed': True,
                    'all_short_lived_process_gaps_enumerated': False,
                }
            row['finished_at'] = utc()
            row['elapsed_seconds'] = time.monotonic() - clock
            row['preparation_start_witness'] = witness
            if resources:
                samples = [p for sample in resources for p in sample['processes']]
                row['resource_summary'] = {
                    'sample_count': len(resources), 'process_samples': len(samples),
                    'sampled_tree_working_set_peak_bytes': max(sum(p['working_set_bytes'] for p in sample['processes']) for sample in resources),
                    'sampled_tree_private_peak_bytes': max(sum(p['private_bytes'] for p in sample['processes']) for sample in resources),
                    'observed_process_os_peak_working_set_bytes': max((p['os_peak_working_set_bytes'] for p in samples), default=None),
                    'minimum_free_disk_bytes': min(s['free_disk_bytes'] for s in resources),
                    'minimum_available_physical_bytes': min(s['available_physical_bytes'] for s in resources),
                }
            try:
                self.source_guard()
                row['source_guard_after'] = True
            except BaseException as error:
                row['source_guard_after'] = repr(error)
                if primary is None:
                    primary = error
            try:
                self.save()
            except BaseException as error:
                row['save_error'] = repr(error)
                if primary is None:
                    primary = error
        cleanup_ok = job is not None and job.record['owned_job_empty'] and not job.record['cleanup_errors']
        if (expected_timeout and isinstance(primary, TimeoutError) and cleanup_ok
                and str(primary) == 'Stage exceeded its declared cap.'
                and row['source_guard_after'] is True
                and 'save_error' not in row and 'exit_observation_error' not in row):
            assert job.record['terminated']
            row['expected_timeout_control_passed'] = True
            self.save()
            return row
        if primary is not None:
            raise primary
        assert cleanup_ok
        if job.record['terminated']:
            assert close_build_descendants and job.record['natural_exit'] and job.record['exit_code'] == 0
            identities = row['post_root_owned_processes']
            assert all(p['creation_filetime'] > 0 for p in identities)
            assert set(job.record['before_cleanup_pids']) <= {p['pid'] for p in identities}
            row['owned_build_cleanup_accepted'] = True
            self.save()
        return row

    def download(self, url, destination, size, expected_sha, deadline, combined=None):
        assert not destination.exists()
        digest = hashlib.sha256()
        received = 0
        with urllib.request.urlopen(url, timeout=30) as response, destination.open('xb') as output:
            while True:
                self.resource_guard(deadline)
                data = response.read(1 << 20)
                if not data:
                    break
                received += len(data)
                assert received <= size, 'Download exceeds pinned size.'
                digest.update(data)
                if combined is not None:
                    combined.update(data)
                output.write(data)
        assert received == size and digest.hexdigest() == expected_sha
        return {'url': url, 'name': destination.name, 'bytes': received, 'sha256': digest.hexdigest()}

    def prepare_data(self):
        wheel = self.work / WHEEL_URL.rsplit('/', 1)[1]
        self.manifest['wheel'] = self.download(WHEEL_URL, wheel, 506232, WHEEL_SHA, time.monotonic() + 60)
        python_dependencies = self.work / 'python-dependencies'
        self.command('install-zstandard', [sys.executable, '-m', 'pip', 'install', '--no-index', '--no-deps',
                                          '--disable-pip-version-check', '--target', str(python_dependencies), str(wheel)], 60)
        sys.path.insert(0, str(python_dependencies))
        import zstandard
        assert zstandard.__version__ == '0.25.0'
        combined = hashlib.sha256()
        deadline = time.monotonic() + 600
        paths = []
        receipts = []
        for name, size, expected in PARTS:
            path = self.data / name
            receipts.append(self.download(RELEASE + name, path, size, expected, deadline, combined))
            paths.append(path)
        assert combined.hexdigest() == COMPRESSED_SHA
        self.manifest['downloads'] = receipts
        self.save()
        self.database = self.data / 'seforim.db'
        database_hash = hashlib.sha256()
        count = 0
        deadline = time.monotonic() + 180
        with JoinedParts(paths) as source, zstandard.ZstdDecompressor().stream_reader(source, read_across_frames=True) as reader, self.database.open('xb') as output:
            while True:
                self.resource_guard(deadline)
                block = reader.read(1 << 20)
                if not block:
                    break
                count += len(block)
                assert count <= 4352114688
                database_hash.update(block)
                output.write(block)
        assert count == 4352114688
        assert self.database.open('rb').read(16) == b'SQLite format 3\x00'
        connection = sqlite3.connect(self.database.as_uri() + '?mode=ro&immutable=1', uri=True)
        try:
            connection.execute('PRAGMA query_only=ON')
            selection = connection.execute('SELECT id,totalLines FROM book WHERE totalLines > 0 AND ((id % 37 = 0 AND totalLines <= 20000) OR id IN (SELECT id FROM book WHERE totalLines > 0 ORDER BY totalLines DESC LIMIT 5)) ORDER BY id').fetchall()
            stress = connection.execute('SELECT id,totalLines FROM book WHERE id IN (SELECT id FROM book WHERE totalLines > 0 ORDER BY totalLines DESC LIMIT 4) ORDER BY id').fetchall()
            assert len(selection) == 225 and sum(row[1] for row in selection) == 777054
            assert len(stress) == 4 and sum(row[1] for row in stress) == 536165
            self.manifest['corpus'] = {'release': 'v41-20261126162443', 'database_bytes': count,
                                       'database_sha256': database_hash.hexdigest(),
                                       'combined_compressed_sha256': COMPRESSED_SHA,
                                       'selected_id_line_counts': selection, 'stress_id_line_counts': stress,
                                       'query_only': True, 'immutable': True,
                                       'metadata_counts_are_not_measured_indexed_docs': True}
        finally:
            connection.close()
        assert not self.database.with_name('lexical.db').exists()
        self.database_stat = self.database.stat()
        # Only these newly downloaded, digest-verified redundant compressed copies.
        self.manifest['removed_own_verified_parts'] = receipts
        for path, receipt in zip(paths, receipts):
            assert path.parent == self.data and path.stat().st_size == receipt['bytes']
            path.unlink()
        self.save()

    def release_artifact(self, directory):
        messages = [json.loads(line) for line in (directory / 'stdout.log').read_text(encoding='utf-8').splitlines()]
        assert [value for value in messages if value.get('reason') == 'build-finished'] == [
            {'reason': 'build-finished', 'success': True}]
        artifacts = [Path(value['executable']).resolve() for value in messages
                     if value.get('reason') == 'compiler-artifact'
                     and value.get('executable') and value['profile']['test']]
        assert len(artifacts) == 1 and artifacts[0].suffix.lower() == '.exe'
        assert artifacts[0].is_relative_to(self.work / 'target')
        return artifacts[0]

    def build(self):
        self.command('install-rust-toolchain', ['rustup', 'toolchain', 'install', RUST, '--profile', 'minimal'], 600)
        self.command('rust-version', ['rustup', 'run', RUST, 'rustc', '-vV'], 20)
        version = (self.output / 'rust-version/stdout.log').read_text()
        assert 'release: 1.99.0' in version and 'host: x86_64-pc-windows-msvc' in version
        self.command('build-release', ['rustup', 'run', RUST, 'cargo', 'test', '--manifest-path', 'rust/Cargo.toml',
                                       '--locked', '--release', '--no-default-features', '--features', 'sqlite-bundled',
                                       '--lib', '--no-run', '--message-format=json-render-diagnostics'], 1200,
                     close_build_descendants=True)
        self.binary = self.release_artifact(self.output / 'build-release')
        self.binary_hash = sha(self.binary)
        self.manifest['binary'] = {'path': str(self.binary), 'sha256': self.binary_hash,
                                   'release': True, 'features': ['sqlite-bundled'],
                                   'flutter_bridge': False, 'semantic_model': False}
        self.command('list-exact-measurement', [str(self.binary), '--list', '--ignored', '--exact', TEST_NAME], 10)
        listing = (self.output / 'list-exact-measurement/stdout.log').read_text()
        assert [line for line in listing.splitlines() if line.endswith(': test')] == [TEST_NAME + ': test']
        self.save()

    def phase(self, name, mode, economy=False, samples=1, measured=False, round_number=None, cap=180):
        assert sha(self.binary) == self.binary_hash
        now = self.database.stat()
        assert (now.st_size, now.st_mtime_ns) == (self.database_stat.st_size, self.database_stat.st_mtime_ns)
        assert not list(self.index.glob('.otzaria-prepare-*')), 'Preparation spool existed before the stage.'
        directory = self.output / name
        env = self.environment.copy()
        env.update({'OTZARIA_PERF_DB': str(self.database), 'OTZARIA_PERF_INDEX': str(self.index),
                    'OTZARIA_PERF_OUT': str(directory / 'records.jsonl'), 'OTZARIA_PERF_MODE': mode,
                    'OTZARIA_PERF_SAMPLES': str(samples)})
        if economy:
            env['OTZARIA_PERF_ECONOMY'] = '1'
        else:
            env.pop('OTZARIA_PERF_ECONOMY', None)
        assert 'OTZARIA_PERF_FULL' not in env and 'OTZARIA_PERF_DUMP_RESULTS' not in env
        row = self.command(name, [str(self.binary), '--ignored', '--exact', TEST_NAME, '--nocapture', '--test-threads=1'],
                           cap, env, {'mode': mode})
        row.update({'mode': mode, 'economy': economy, 'round': round_number, 'measured': measured,
                    'samples_argument': samples, 'spools_absent_before': True})
        assert row['resource_summary']['process_samples'] > 0
        sampled = [json.loads(line) for line in (directory / 'resources.jsonl').read_text().splitlines()]
        self.accept_owned_tree(row, sampled, str(self.binary))
        parsed = validate(directory, mode, samples, row['preparation_start_witness'], self.expected_fingerprints)
        if mode == 'build':
            self.index_docs = parsed['indexing']['docs']
        else:
            assert parsed['setup']['docs'] == self.index_docs
            identity = {k: parsed['setup'][k] for k in ('docs', 'snapshot', 'segments')}
            if self.expected_setup is None:
                self.expected_setup = identity
            assert identity == self.expected_setup, 'Published index snapshot changed.'
        if mode in ('index', 'mixed'):
            if self.stress_docs is None:
                self.stress_docs = parsed['indexing']['docs']
            assert parsed['indexing']['docs'] == self.stress_docs, 'Stress document count differs across modes/runs.'
        if mode == 'search' and self.expected_fingerprints is None:
            self.expected_fingerprints = parsed['fingerprints']
        parsed.pop('fingerprints')
        row.update(parsed)
        row['indexing_duration_scope'] = 'mixed_phase_elapsed_including_final_search_and_join' if mode == 'mixed' else 'index_only_call_elapsed' if mode == 'index' else None
        row['accepted'] = True
        self.save()
        return row

    def accept_owned_tree(self, row, sampled, executable):
        admitted = summarize_owned_tree(sampled, row['process'], executable)
        # Existing whole-Job measurements must be preserved exactly, not silently
        # replaced by the smaller root-only values.
        for field in ('sampled_tree_working_set_peak_bytes', 'sampled_tree_private_peak_bytes'):
            assert admitted['resource_summary'][field] == row['resource_summary'][field]
        row['resource_summary'].update(admitted.pop('resource_summary'))
        row.update(admitted)
        self.save()

    def run(self):
        row = self.command('owned-normal-control', [sys.executable, '-c', 'import time; print("owned-control-ok"); time.sleep(1.0)'], 10)
        sampled = [json.loads(line) for line in (self.output / row['name'] / 'resources.jsonl').read_text().splitlines()]
        self.accept_owned_tree(row, sampled, sys.executable)
        self.command('owned-timeout-control', [sys.executable, '-c',
                     'import subprocess,sys,time; subprocess.Popen([sys.executable,"-c","import time; time.sleep(30)"]); time.sleep(30)'],
                     1, expected_timeout=True)
        control = self.manifest['stages'][-1]
        assert len(control['process']['before_cleanup_pids']) >= 2
        control = self.command('owned-build-cleanup-control', [sys.executable, '-c',
                               'import subprocess,sys; subprocess.Popen([sys.executable,"-c","import time; time.sleep(30)"]); print("parent-exit-zero")'],
                               10, close_build_descendants=True)
        assert control['owned_build_cleanup_accepted']
        assert control['process']['natural_exit'] and control['process']['exit_code'] == 0
        assert control['process']['before_cleanup_pids'] and control['process']['owned_job_empty']
        row = self.command('owned-natural-child-control', [sys.executable, '-c',
                           'import subprocess,sys,time; p=subprocess.Popen([sys.executable,"-c","import time; time.sleep(0.7)"]); time.sleep(1.0); assert p.wait()==0'], 10)
        sampled = [json.loads(line) for line in (self.output / row['name'] / 'resources.jsonl').read_text().splitlines()]
        self.accept_owned_tree(row, sampled, sys.executable)
        assert any(not item['root'] and normalized_image(item['image_path']) == normalized_image(sys.executable)
                   for item in row['process_inventory']), 'The explicit natural child was not observed.'
        self.prepare_data()
        self.build()
        self.phase('initial-index-build', 'build', cap=300)
        self.phase('uncounted-warmup', 'search', samples=1, cap=90)
        pilot = [self.phase('pilot-search', 'search', samples=5)]
        for economy in (False, True):
            label = 'economy' if economy else 'normal'
            pilot.append(self.phase('pilot-index-' + label, 'index', economy))
            pilot.append(self.phase('pilot-mixed-' + label, 'mixed', economy))
        durations = {row['name']: row['elapsed_seconds'] for row in pilot}
        estimate = 5 * 1.5 * (durations['pilot-search'] * 21 / 5 + sum(v for k, v in durations.items() if k != 'pilot-search'))
        remaining = self.deadline - CLEANUP_SECONDS - time.monotonic()
        self.manifest['pilot'] = {'accepted': True, 'rounds_planned': 5,
                                   'estimated_measured_seconds_with_margin': estimate,
                                   'remaining_seconds': remaining,
                                   'pilot_samples_are_measured_credit': False}
        self.save()
        assert estimate + 90 < remaining, 'Insufficient bounded budget for five complete rounds.'
        for round_number in range(1, 6):
            self.phase(f'round-{round_number}-search', 'search', samples=21, measured=True, round_number=round_number)
            order = (False, True) if round_number % 2 else (True, False)
            for economy in order:
                label = 'economy' if economy else 'normal'
                self.phase(f'round-{round_number}-index-{label}', 'index', economy, measured=True, round_number=round_number)
                self.phase(f'round-{round_number}-mixed-{label}', 'mixed', economy, measured=True, round_number=round_number)
        self.phase('final-snapshot-and-result-control', 'search', samples=1, cap=90)
        hash_deadline = time.monotonic() + 180
        assert sha(self.database, lambda: self.resource_guard(hash_deadline)) == self.manifest['corpus']['database_sha256']
        self.manifest['database_final_hash_unchanged'] = True
        summary = summarize(self.manifest['stages'])
        summary['mode_order_by_round'] = [['normal', 'economy'], ['economy', 'normal'], ['normal', 'economy'], ['economy', 'normal'], ['normal', 'economy']]
        summary['complete_measured_rounds'] = 5
        write_json(self.output / 'summary.json', summary)
        self.manifest['summary_sha256'] = sha(self.output / 'summary.json')
        self.manifest['complete'] = True


def main():
    runner = None
    failure = None
    try:
        runner = Runner()
        runner.run()
    except BaseException as error:
        failure = error
        if runner is not None:
            runner.manifest['failure'] = repr(error)
            runner.manifest['complete'] = False
        else:
            output = HARNESS_ROOT / 'measurement-output'
            try:
                output.mkdir(exist_ok=True)
                write_json(output / 'preflight-failure.json', {'at': utc(), 'failure': repr(error), 'complete': False})
            except BaseException as save_error:
                print('Preflight receipt error: ' + repr(save_error), file=sys.stderr)
    finally:
        if runner is not None:
            try:
                runner.source_guard()
                runner.manifest['final_source_guard'] = True
            except BaseException as error:
                runner.manifest['complete'] = False
                runner.manifest['finalization_errors'].append(repr(error))
                failure = failure or error
            runner.manifest['finished_at'] = utc()
            runner.manifest['elapsed_seconds'] = time.monotonic() - runner.started
            runner.manifest['all_owned_jobs_empty'] = all(row.get('process', {}).get('owned_job_empty', False) for row in runner.manifest['stages'])
            if not runner.manifest['all_owned_jobs_empty']:
                runner.manifest['complete'] = False
                failure = failure or RuntimeError('Owned process cleanup was incomplete.')
            if time.monotonic() > runner.deadline:
                runner.manifest['complete'] = False
                runner.manifest['finalization_errors'].append('Finalization exceeded the total 5400-second budget.')
                failure = failure or TimeoutError('Total measurement budget exceeded.')
            try:
                runner.save()
            except BaseException as error:
                runner.manifest['complete'] = False
                runner.manifest['finalization_errors'].append(repr(error))
                failure = failure or error
            try:
                def final_guard():
                    if time.monotonic() > runner.deadline:
                        raise TimeoutError('Artifact inventory exceeded the total budget.')
                inventory = {str(p.relative_to(runner.output)): {'size': p.stat().st_size, 'sha256': sha(p, final_guard)}
                             for p in runner.output.rglob('*') if p.is_file()}
                write_json(runner.output / 'artifact-inventory.json', inventory)
                final_guard()
            except BaseException as error:
                runner.manifest['complete'] = False
                runner.manifest['finalization_errors'].append(repr(error))
                failure = failure or error
                try:
                    runner.save()
                except BaseException:
                    pass  # Preserve the original failure; never turn a failed save into success.
    if failure:
        print(repr(failure), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
