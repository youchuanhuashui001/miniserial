"""Bound Miniserial's rotated JSONL logs without touching other files."""
import fcntl
import os
import re
import stat
import time
from contextlib import contextmanager
from pathlib import Path


RETENTION_LIMIT = 300 * 1024 * 1024
MAX_FILE_MB = 300
LOG_NAME = re.compile(r'miniserial-\d{4}-\d{2}-\d{2}-[0-9a-f]{12}-\d{4,}\.jsonl\Z')


@contextmanager
def retention_guard(directory):
    # Serialize quota checks and writes across local Miniserial instances.
    with (Path(directory) / '.miniserial-retention.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def prune_logs(directory, *, protected=(), incoming=0, limit=RETENTION_LIMIT, before_ns=None):
    """Remove oldest closed Miniserial logs until the next write fits the quota.

    Caller holds retention_guard. Active writers hold an exclusive file lock.
    before_ns protects a newly rotated file when supervising an older service.
    """
    directory = Path(directory)
    protected = {Path(path) for path in protected}
    files = []
    with os.scandir(directory) as entries:
        for entry in entries:
            if not LOG_NAME.fullmatch(entry.name):
                continue
            try:
                info = entry.stat(follow_symlinks=False)
            except FileNotFoundError:
                continue
            if stat.S_ISREG(info.st_mode):
                files.append((Path(entry.path), info))
    total = sum(info.st_size for _, info in files)
    for path, info in sorted(files, key=lambda item: (item[1].st_mtime_ns, item[0].name)):
        if total + incoming <= limit:
            break
        if path in protected or (before_ns is not None and info.st_mtime_ns >= before_ns):
            continue
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except FileNotFoundError:
            total -= info.st_size
            continue
        try:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            current = os.fstat(fd)
            if current.st_ino != info.st_ino or current.st_dev != info.st_dev:
                continue
            if before_ns is not None and current.st_mtime_ns >= before_ns:
                continue
            path.unlink()
            total -= info.st_size
        finally:
            os.close(fd)
    return total


def watch_existing_service(url):
    """Maintain quota for an already connected legacy process until it restarts."""
    import json
    from urllib.request import urlopen
    from urllib.error import URLError

    instance = None
    failures = 0
    while True:
        try:
            snapshot = time.time_ns()
            with urlopen(f'{url}/api/serial/state?after=999999999999', timeout=3) as response:
                state = json.load(response)
        except (URLError, TimeoutError, OSError):
            failures += 1
            if failures >= 10:
                return
            time.sleep(1)
            continue
        failures = 0
        if instance is None:
            instance = state['instance']
        recording = state['recording']
        if state['instance'] != instance or 'retentionLimit' in recording:
            return
        directory = Path(recording['directory']).expanduser()
        if directory.is_dir():
            protected = [recording['file']] if recording['active'] and recording.get('file') else []
            try:
                with retention_guard(directory):
                    # Leave headroom for writes between checks in the legacy service.
                    prune_logs(directory, protected=protected, incoming=4 * 1024 * 1024,
                               before_ns=snapshot)
            except OSError as error:
                print(f'日志清理失败：{error}', flush=True)
        time.sleep(1)


if __name__ == '__main__':
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--watch', required=True, help='当前运行中的本地 Miniserial URL')
    args = parser.parse_args()
    watch_existing_service(args.watch.rstrip('/'))
