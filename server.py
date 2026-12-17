#!/usr/bin/env python3
"""Serve Miniserial and manage a persistent real serial connection."""
import argparse
import datetime as dt
import fcntl
import json
import os
import signal
import webbrowser
from pathlib import Path
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock, Timer
from uuid import uuid4
from urllib.parse import parse_qs, urlsplit

from serial_session import SerialSession
from log_retention import RETENTION_LIMIT, MAX_FILE_MB, prune_logs, retention_guard


ROOT = Path(__file__).resolve().parent
DEFAULT_DIRECTORY = Path.home() / 'miniserial-logs'
MAX_REQUEST = 8 * 1024 * 1024


class Recording:
    def __init__(self, directory, size_mb):
        self.directory = Path(directory).expanduser().resolve()
        self.directory.mkdir(parents=True, exist_ok=True)
        self.limit = min(size_mb, MAX_FILE_MB) * 1024 * 1024
        self.id = uuid4().hex[:12]
        self.file = None
        self.day = None
        self.part = 0
        self.size = 0
        self.total = 0
        self.retained_bytes = 0
        self.last_sequence = 0
        self.lock = Lock()
        self.closed = False
        self.rotate(dt.datetime.now().astimezone().date().isoformat())
        try:
            with retention_guard(self.directory):
                self.retained_bytes = prune_logs(self.directory, protected=[self.path])
        except OSError:
            self.file.close()
            raise

    def rotate(self, day):
        part = self.part + 1 if self.day == day else 1
        path = self.directory / f'miniserial-{day}-{self.id}-{part:04d}.jsonl'
        new_file = path.open('ab')
        try:
            fcntl.flock(new_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            new_file.close()
            raise
        size = path.stat().st_size
        if self.file:
            self.file.close()
        self.part, self.day, self.path, self.file, self.size = part, day, path, new_file, size

    def status(self):
        return {'id': self.id, 'directory': str(self.directory), 'file': str(self.path),
                'bytes': self.total, 'sequence': self.last_sequence, 'active': not self.closed,
                'retainedBytes': self.retained_bytes, 'retentionLimit': RETENTION_LIMIT}

    def append(self, entries):
        with self.lock:
            if self.closed:
                raise ValueError('记录已停止')
            pending = bytearray()
            sequence = self.last_sequence
            for entry in entries:
                next_sequence = entry['sequence']
                if next_sequence <= self.last_sequence:
                    continue
                if next_sequence != sequence + 1:
                    raise ValueError('日志序号不连续')
                # Preserve raw serial bytes, including CR/LF, NUL and invalid UTF-8.
                payload = bytes.fromhex(entry['hex'])
                timestamp = dt.datetime.fromisoformat(entry['timestamp'].replace('Z', '+00:00'))
                direction = entry['direction']
                if direction not in ('rx', 'tx', 'sys'):
                    raise ValueError('无效的日志方向')
                record = {'timestamp': timestamp.isoformat(), 'direction': direction.upper(),
                          'sequence': next_sequence, 'text': payload.decode('utf-8', errors='replace'),
                          'hex': payload.hex()}
                line = (json.dumps(record, ensure_ascii=False) + '\n').encode('utf-8')
                day = timestamp.astimezone().date().isoformat()
                # Split oversized sessions by local calendar date and file size.
                current_size = self.size + len(pending)
                if day > self.day or (current_size and current_size + len(line) > self.limit):
                    self.commit(pending, sequence)
                    pending.clear()
                    self.rotate(max(day, self.day))
                pending.extend(line)
                sequence = next_sequence
            self.commit(pending, sequence)
            return self.status()

    def commit(self, pending, sequence):
        if not pending:
            return
        offset = self.size
        with retention_guard(self.directory):
            retained = prune_logs(self.directory, protected=[self.path], incoming=len(pending))
            if retained + len(pending) > RETENTION_LIMIT:
                raise OSError('日志目录已达 300 MB，当前文件或其他活跃记录占用空间')
            try:
                self.file.write(pending)
                self.file.flush()
                os.fsync(self.file.fileno())
            except OSError:
                # Retry an unacknowledged batch without leaving a partial record behind.
                self.file.seek(offset)
                self.file.truncate(offset)
                raise
            self.retained_bytes = retained + len(pending)
        self.size += len(pending)
        self.total += len(pending)
        self.last_sequence = sequence

    def stop(self):
        with self.lock:
            if not self.closed:
                self.file.close()
                self.closed = True
            return self.status()


session = SerialSession(Recording, DEFAULT_DIRECTORY)


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(ROOT), **kwargs)

    def send_json(self, data, status=200):
        body = json.dumps(data, ensure_ascii=False).encode('utf-8')
        self.send_response(status)
        self.send_header('Content-Type', 'application/json; charset=utf-8')
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def valid_host(self):
        return self.headers.get('Host', '').split(':')[0] in ('127.0.0.1', 'localhost')

    def log_request(self, code='-', size='-'):
        if self.path.startswith('/api/serial/state') and str(code) == '200':
            return
        super().log_request(code, size)

    def do_GET(self):
        if not self.valid_host():
            self.send_error(403)
            return
        url = urlsplit(self.path)
        try:
            if url.path == '/api/serial/ports':
                self.send_json({'ports': session.ports()})
            elif url.path == '/api/serial/state':
                after = int(parse_qs(url.query).get('after', ['0'])[0])
                self.send_json(session.state(max(0, after)))
            elif url.path == '/api/log/config':
                self.send_json({'directory': str(DEFAULT_DIRECTORY)})
            elif url.path in ('/', '/index.html', '/style.css', '/app.js', '/recording.js', '/terminal.js',
                              '/node_modules/@xterm/xterm/lib/xterm.js',
                              '/node_modules/@xterm/xterm/css/xterm.css',
                              '/node_modules/@xterm/addon-fit/lib/addon-fit.js'):
                super().do_GET()
            else:
                self.send_error(404)
        except (ValueError, OSError) as error:
            self.send_json({'error': str(error)}, 400)

    def do_POST(self):
        origin = self.headers.get('Origin')
        if not self.valid_host() or (origin and origin != f'http://{self.headers.get("Host")}'):
            self.send_json({'error': 'Invalid origin'}, 403)
            return
        try:
            if self.path == '/api/serial/file':
                if self.headers.get_content_type() != 'application/octet-stream':
                    raise ValueError('需要二进制文件数据')
                length = int(self.headers.get('Content-Length', 0))
                if length <= 0:
                    raise ValueError('文件为空')
                self.connection.settimeout(20)
                self.send_json({'sent': session.send_file(self.rfile, length)})
                return
            if self.headers.get_content_type() != 'application/json':
                raise ValueError('需要 JSON 数据')
            length = int(self.headers.get('Content-Length', 0))
            if not 0 < length <= MAX_REQUEST:
                raise ValueError('无效的数据长度')
            data = json.loads(self.rfile.read(length))
            if self.path == '/api/serial/connect':
                self.send_json(session.connect(data['config'], data.get('logging', {})))
            elif self.path == '/api/serial/disconnect':
                self.send_json(session.disconnect())
            elif self.path == '/api/serial/send':
                if 'hex' in data:
                    payload = bytes.fromhex(data['hex'])
                else:
                    encoding = data.get('encoding', 'UTF-8').lower()
                    if encoding not in ('utf-8', 'ascii', 'gbk'):
                        raise ValueError('不支持的编码')
                    payload = data['text'].encode(encoding)
                if not payload:
                    raise ValueError('发送内容不能为空')
                self.send_json({'sent': session.send(payload)})
            elif self.path == '/api/serial/controls':
                self.send_json(session.controls(data))
            elif self.path == '/api/log/start':
                self.send_json(session.start_recording(data.get('directory'), int(data['sizeMB'])))
            elif self.path == '/api/log/stop':
                self.send_json(session.stop_recording())
            else:
                self.send_error(404)
        except (ValueError, KeyError, TypeError, OSError) as error:
            self.send_json({'error': str(error)}, 400)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--port', type=int, default=8765, help='本地界面 HTTP 端口')
    parser.add_argument('--open', action='store_true', help='打开本地工作台')
    parser.add_argument('--device', help='启动时连接指定串口')
    parser.add_argument('--baud', type=int, default=115200)
    args = parser.parse_args()
    server = ThreadingHTTPServer(('127.0.0.1', args.port), Handler)
    url = f'http://127.0.0.1:{args.port}'
    print(f'Miniserial: {url}', flush=True)
    def shutdown_signal(*_args):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, shutdown_signal)
    try:
        if args.device:
            session.connect({'port': args.device, 'baud': args.baud, 'bits': 8, 'parity': 'N', 'stop': 1, 'flow': 'None'}, {})
        if args.open:
            Timer(0.2, webbrowser.open, args=(url,)).start()
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        session.close()
        server.server_close()
