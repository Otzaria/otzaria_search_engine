"""Bounded Windows children. Assign the suspended process before any child code runs."""
import ctypes
import json
import os
import shutil
import subprocess
import time
import traceback
from ctypes import wintypes as W
from pathlib import Path


class MemoryStatus(ctypes.Structure):
    _fields_ = [('length', W.DWORD), ('load', W.DWORD)] + [
        (n, ctypes.c_ulonglong) for n in
        ('total_physical', 'available_physical', 'total_page', 'available_page',
         'total_virtual', 'available_virtual', 'available_extended')]


class BasicLimits(ctypes.Structure):
    _fields_ = [('process_user_time', ctypes.c_longlong),
                ('job_user_time', ctypes.c_longlong), ('flags', W.DWORD),
                ('minimum_working_set', ctypes.c_size_t),
                ('maximum_working_set', ctypes.c_size_t), ('active_limit', W.DWORD),
                ('affinity', ctypes.c_size_t), ('priority', W.DWORD),
                ('scheduling', W.DWORD)]


class IoCounters(ctypes.Structure):
    _fields_ = [(n, ctypes.c_ulonglong) for n in
                ('read_ops', 'write_ops', 'other_ops', 'read_bytes', 'write_bytes', 'other_bytes')]


class ExtendedLimits(ctypes.Structure):
    _fields_ = [('basic', BasicLimits), ('io', IoCounters)] + [
        (n, ctypes.c_size_t) for n in
        ('process_memory', 'job_memory', 'peak_process_memory', 'peak_job_memory')]


class ProcessIds(ctypes.Structure):
    _fields_ = [('assigned', W.DWORD), ('count', W.DWORD),
                ('ids', ctypes.c_size_t * 512)]


class MemoryCounters(ctypes.Structure):
    _fields_ = [('cb', W.DWORD), ('page_faults', W.DWORD)] + [
        (n, ctypes.c_size_t) for n in
        ('peak_working_set', 'working_set', 'peak_paged_pool', 'paged_pool',
         'peak_nonpaged_pool', 'nonpaged_pool', 'pagefile', 'peak_pagefile', 'private_bytes')]


def filetime(value):
    return (value.dwHighDateTime << 32) | value.dwLowDateTime


class WindowsApi:
    def __init__(self):
        if os.name != 'nt':
            raise RuntimeError('The measurement runner requires Windows.')
        self.k = ctypes.WinDLL('kernel32', use_last_error=True)
        declarations = {
            'CreateJobObjectW': ([ctypes.c_void_p, W.LPCWSTR], W.HANDLE),
            'SetInformationJobObject': ([W.HANDLE, ctypes.c_int, ctypes.c_void_p, W.DWORD], W.BOOL),
            'AssignProcessToJobObject': ([W.HANDLE, W.HANDLE], W.BOOL),
            'QueryInformationJobObject': ([W.HANDLE, ctypes.c_int, ctypes.c_void_p, W.DWORD, ctypes.c_void_p], W.BOOL),
            'TerminateJobObject': ([W.HANDLE, W.UINT], W.BOOL),
            'CloseHandle': ([W.HANDLE], W.BOOL),
            'ResumeThread': ([W.HANDLE], W.DWORD),
            'WaitForSingleObject': ([W.HANDLE, W.DWORD], W.DWORD),
            'GetExitCodeProcess': ([W.HANDLE, ctypes.POINTER(W.DWORD)], W.BOOL),
            'OpenProcess': ([W.DWORD, W.BOOL, W.DWORD], W.HANDLE),
            'IsProcessInJob': ([W.HANDLE, W.HANDLE, ctypes.POINTER(W.BOOL)], W.BOOL),
            'GetProcessTimes': ([W.HANDLE] + [ctypes.POINTER(W.FILETIME)] * 4, W.BOOL),
            'QueryFullProcessImageNameW': ([W.HANDLE, W.DWORD, W.LPWSTR, ctypes.POINTER(W.DWORD)], W.BOOL),
            'K32GetProcessMemoryInfo': ([W.HANDLE, ctypes.c_void_p, W.DWORD], W.BOOL),
            'GlobalMemoryStatusEx': ([ctypes.POINTER(MemoryStatus)], W.BOOL),
        }
        for name, (args, result) in declarations.items():
            function = getattr(self.k, name)
            function.argtypes, function.restype = args, result

    @staticmethod
    def checked(ok):
        if not ok:
            raise ctypes.WinError(ctypes.get_last_error())

    def memory(self):
        result = MemoryStatus()
        result.length = ctypes.sizeof(result)
        self.checked(self.k.GlobalMemoryStatusEx(ctypes.byref(result)))
        return {'total_physical_bytes': result.total_physical,
                'available_physical_bytes': result.available_physical,
                'load_percent': result.load}

    def exited(self, handle, timeout_ms=0):
        result = self.k.WaitForSingleObject(handle, timeout_ms)
        if result == 0:
            return True
        if result == 258:  # WAIT_TIMEOUT
            return False
        if result == 0xFFFFFFFF:  # WAIT_FAILED
            raise ctypes.WinError(ctypes.get_last_error())
        raise RuntimeError(f'Unexpected process wait result: {result}')

    def times(self, handle):
        values = [W.FILETIME() for _ in range(4)]
        self.checked(self.k.GetProcessTimes(handle, *(ctypes.byref(v) for v in values)))
        return {'creation_filetime': filetime(values[0]),
                'kernel_100ns': filetime(values[2]), 'user_100ns': filetime(values[3])}

    def image(self, handle):
        buffer = ctypes.create_unicode_buffer(32768)
        size = W.DWORD(len(buffer))
        self.checked(self.k.QueryFullProcessImageNameW(handle, 0, buffer, ctypes.byref(size)))
        if not 0 < size.value < len(buffer):
            raise RuntimeError('Missing or truncated process image identity.')
        return buffer.value


class OwnedJob:
    def __init__(self, api, argv, cwd, env, directory):
        import _winapi
        import msvcrt
        self.api, self.directory = api, Path(directory)
        self.directory.mkdir()
        self.job = self.process = self.thread = None
        self.streams = []
        self.record = {'argv': list(argv), 'cwd': str(cwd), 'pid': None,
                       'terminated': False, 'cleanup_errors': [], 'owned_job_empty': False}
        try:
            self.job = api.k.CreateJobObjectW(None, None)
            api.checked(self.job)
            limits = ExtendedLimits()
            limits.basic.flags = 0x2000 | 0x8  # KILL_ON_JOB_CLOSE, ACTIVE_PROCESS
            limits.basic.active_limit = 64
            api.checked(api.k.SetInformationJobObject(self.job, 9, ctypes.byref(limits), ctypes.sizeof(limits)))
            stdin = open(os.devnull, 'rb')
            stdout = open(self.directory / 'stdout.log', 'wb')
            stderr = open(self.directory / 'stderr.log', 'wb')
            self.streams = [stdin, stdout, stderr]
            handles = [msvcrt.get_osfhandle(stream.fileno()) for stream in self.streams]
            for handle in handles:
                os.set_handle_inheritable(handle, True)
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESTDHANDLES
            startup.hStdInput, startup.hStdOutput, startup.hStdError = handles
            executable = shutil.which(str(argv[0]), path=env.get('PATH'))
            if executable is None:
                raise FileNotFoundError(argv[0])
            self.record['executable'] = executable
            flags = 0x4 | 0x200 | 0x8000000  # SUSPENDED, NEW_PROCESS_GROUP, NO_WINDOW
            self.process, self.thread, self.pid, _ = _winapi.CreateProcess(
                executable, subprocess.list2cmdline([executable, *argv[1:]]),
                None, None, True, flags, env, str(cwd), startup)
            self.record['pid'] = self.pid
            self.record.update(api.times(self.process))
            self.record['image_path'] = api.image(self.process)
            if os.path.normcase(os.path.abspath(self.record['image_path'])) != os.path.normcase(os.path.abspath(executable)):
                raise RuntimeError('Created root image differs from the requested executable.')
            api.checked(api.k.AssignProcessToJobObject(self.job, self.process))
            self.record['assigned_before_resume'] = True
            previous_suspend_count = api.k.ResumeThread(self.thread)
            self.record['resume_previous_suspend_count'] = previous_suspend_count
            if previous_suspend_count == 0xFFFFFFFF:
                raise ctypes.WinError(ctypes.get_last_error())
            if previous_suspend_count != 1:
                raise RuntimeError(f'Unexpected initial suspend count: {previous_suspend_count}')
            api.k.CloseHandle(self.thread)
            self.thread = None
            self.started = time.monotonic()
        except BaseException as primary:
            self.record['launch_failure'] = repr(primary)
            try:
                if self.record.get('assigned_before_resume'):
                    api.checked(api.k.TerminateJobObject(self.job, 1))
                elif self.process is not None:
                    # Before assignment, this retained suspended-process handle is ours.
                    _winapi.TerminateProcess(self.process, 1)
                if self.process is not None and not api.exited(self.process, 5000):
                    raise RuntimeError('Created process did not terminate after launch failure.')
                if self.job is not None:
                    self.record['after_cleanup_pids'] = self.pids()
                    self.record['owned_job_empty'] = not self.record['after_cleanup_pids']
            except BaseException as cleanup_error:
                self.record['cleanup_errors'].append(repr(cleanup_error))
            finally:
                try:
                    self.close()
                except BaseException as cleanup_error:
                    self.record['cleanup_errors'].append(repr(cleanup_error))
                try:
                    (self.directory / 'process.json').write_text(json.dumps(self.record, indent=2) + '\n')
                except BaseException as save_error:
                    self.record['cleanup_errors'].append(repr(save_error))
            raise
        finally:
            for stream in self.streams:
                if not stream.closed:
                    os.set_handle_inheritable(msvcrt.get_osfhandle(stream.fileno()), False)

    def pids(self):
        result = ProcessIds()
        self.api.checked(self.api.k.QueryInformationJobObject(
            self.job, 3, ctypes.byref(result), ctypes.sizeof(result), None))
        if result.count > 512 or result.assigned > 512:
            raise RuntimeError('Owned job process inventory exceeds the bounded capacity.')
        return list(result.ids[:result.count])

    def confirm_image_query_exit(self, handle, pid, error, deadline):
        """Admit a missing sample only after positive exit on this retained handle."""
        event = {'operation': 'QueryFullProcessImageNameW', 'pid': pid,
                 'original_error': repr(error), 'original_winerror': getattr(error, 'winerror', None),
                 'original_traceback': traceback.format_exc(), 'in_owned_job': True,
                 'status': 'confirmation_pending', 'exit_confirmed': False,
                 'image_path': None, 'memory_observation': None,
                 'lifetime_memory_peak_known': False, 'confirmation_errors': []}
        self.record.setdefault('image_query_exit_events', []).append(event)
        try:
            event['same_handle_times'] = self.api.times(handle)
            creation = event['same_handle_times']['creation_filetime']
            if type(creation) is not int or creation <= 0:
                raise RuntimeError('Missing creation identity for failed image query.')
            remaining_ms = int((deadline - time.monotonic()) * 1000)
            timeout_ms = min(50, remaining_ms)
            event['wait_requested_ms'] = max(0, timeout_ms)
            if timeout_ms <= 0:
                raise TimeoutError('No stage/controller budget for exit confirmation.')
            wait_started = time.monotonic()
            event['wait_started_elapsed_seconds'] = wait_started - self.started
            try:
                event['exit_confirmed'] = self.api.exited(handle, timeout_ms)
            finally:
                event['wait_elapsed_seconds'] = time.monotonic() - wait_started
            if time.monotonic() >= deadline:
                raise TimeoutError('Exit confirmation reached the stage/controller deadline.')
            event['wait_result'] = 'WAIT_OBJECT_0' if event['exit_confirmed'] else 'WAIT_TIMEOUT'
            if event['exit_confirmed']:
                event['status'] = 'exited_before_complete_sample'
                return
            event['status'] = 'still_active_after_bounded_wait'
        except BaseException as confirmation_error:
            event['status'] = 'confirmation_failed'
            event['confirmation_errors'].append(repr(confirmation_error))
        # The original image-query failure, not a context error, remains primary.
        raise error

    def sample(self, deadline):
        result = []
        for pid in self.pids():
            handle = None
            operation = 'OpenProcess'
            pending_api_error = None
            member_value = None
            image_path = None
            try:
                handle = self.api.k.OpenProcess(0x1000 | 0x10 | 0x00100000, False, pid)
                if not handle:
                    # Capture the failing call's error before any follow-up API.
                    pending_api_error = ctypes.WinError(ctypes.get_last_error())
                    operation = 'QueryInformationJobObject after OpenProcess failure'
                    if pid not in self.pids():
                        continue
                    operation = 'OpenProcess'
                    raise pending_api_error
                member = W.BOOL()
                operation = 'IsProcessInJob'
                self.api.checked(self.api.k.IsProcessInJob(handle, self.job, ctypes.byref(member)))
                member_value = bool(member.value)
                if not member_value:
                    continue  # A reused PID cannot become a measured child.
                operation = 'WaitForSingleObject before image query'
                if self.api.exited(handle):
                    continue
                try:
                    operation = 'QueryFullProcessImageNameW'
                    image_path = self.api.image(handle)
                except OSError as error:
                    pending_api_error = error
                    operation = 'QueryFullProcessImageNameW'
                    self.confirm_image_query_exit(handle, pid, error, deadline)
                    continue
                counters = MemoryCounters()
                counters.cb = ctypes.sizeof(counters)
                operation = 'K32GetProcessMemoryInfo'
                if not self.api.k.K32GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
                    pending_api_error = ctypes.WinError(ctypes.get_last_error())
                    operation = 'WaitForSingleObject after memory query failure'
                    if self.api.exited(handle):
                        continue
                    operation = 'K32GetProcessMemoryInfo'
                    raise pending_api_error
                operation = 'GetProcessTimes'
                result.append({'pid': pid, **self.api.times(handle),
                               'image_path': image_path, 'in_owned_job': True,
                               'working_set_bytes': counters.working_set,
                               'private_bytes': counters.private_bytes,
                               'os_peak_working_set_bytes': counters.peak_working_set})
            except BaseException as primary:
                # Every unconfirmed error still aborts the command.
                # Context collection must never hide or replace that primary error.
                context = {'operation': operation, 'pid': pid,
                           'primary_error': repr(primary),
                           'primary_winerror': getattr(primary, 'winerror', None),
                           'original_api_error': repr(pending_api_error) if pending_api_error else None,
                           'original_winerror': getattr(pending_api_error, 'winerror', None),
                           'handle_acquired': bool(handle), 'in_owned_job': member_value,
                           'image_path_observed_before_failure': image_path,
                           'context_errors': []}
                try:
                    context['job_pids_after_failure'] = self.pids()
                except BaseException as error:
                    context['context_errors'].append({'operation': 'QueryInformationJobObject', 'error': repr(error)})
                if handle:
                    try:
                        context['handle_exited_after_failure'] = self.api.exited(handle)
                    except BaseException as error:
                        context['context_errors'].append({'operation': 'WaitForSingleObject', 'error': repr(error)})
                    if member_value is True:
                        try:
                            context['same_handle_times_after_failure'] = self.api.times(handle)
                        except BaseException as error:
                            context['context_errors'].append({'operation': 'GetProcessTimes', 'error': repr(error)})
                self.record['sampling_failure'] = context
                raise
            finally:
                if handle:
                    self.api.k.CloseHandle(handle)
        return result

    def exited(self):
        return self.api.exited(self.process)

    def exit_code(self):
        value = W.DWORD()
        self.api.checked(self.api.k.GetExitCodeProcess(self.process, ctypes.byref(value)))
        return value.value

    def cleanup(self):
        try:
            remaining = self.pids()
            self.record['before_cleanup_pids'] = remaining
            if remaining:
                self.record['terminated'] = True
                self.api.checked(self.api.k.TerminateJobObject(self.job, 1))
                deadline = time.monotonic() + 15
                while self.pids() and time.monotonic() < deadline:
                    time.sleep(0.05)
            remaining = self.pids()
            self.record['after_cleanup_pids'] = remaining
            self.record['owned_job_empty'] = not remaining
            if remaining:
                raise RuntimeError('Owned job did not become empty.')
        except BaseException as error:
            self.record['cleanup_errors'].append(repr(error))
        finally:
            try:
                self.close()
            except BaseException as error:
                self.record['cleanup_errors'].append(repr(error))
            try:
                (self.directory / 'process.json').write_text(json.dumps(self.record, indent=2) + '\n')
            except BaseException as error:
                self.record['cleanup_errors'].append(repr(error))

    def close(self):
        for handle_name in ('thread', 'process', 'job'):
            handle = getattr(self, handle_name)
            if handle is not None:
                self.api.k.CloseHandle(handle)
                setattr(self, handle_name, None)
        for stream in self.streams:
            stream.close()

