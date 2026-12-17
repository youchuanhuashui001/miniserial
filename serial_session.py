"""Own a serial connection and its independent, persistent recording worker."""
import datetime as dt
import time
from collections import deque
from itertools import islice
from threading import Condition, Event, Lock, Thread
from uuid import uuid4

import serial
from serial.tools import list_ports
from log_retention import MAX_FILE_MB


class SerialSession:
    MAX_EVENTS = 10000
    MAX_HISTORY_BYTES = 8 * 1024 * 1024
    MAX_PENDING_BYTES = 32 * 1024 * 1024

    def __init__(self, recording_factory, default_directory):
        self.recording_factory = recording_factory
        self.default_directory = default_directory
        self.instance = uuid4().hex
        self.condition = Condition()
        self.operation = Lock()
        self.port = None
        self.reader = None
        self.reader_stop = Event()
        self.cancel_io = Event()
        self.reconnect_stop = Event()
        self.reconnecting = False
        self.connected_at = None
        self.config = None
        self.error = ''
        self.events = deque()
        self.event_bytes = 0
        self.event_sequence = 0
        self.rx_bytes = 0
        self.tx_bytes = 0
        self.recording = None
        self.recording_accept = False
        self.recording_error = ''
        self.recording_sequence = 0
        self.pending = deque()
        self.pending_bytes = 0
        self.writer_stop = False
        self.writer_busy = False
        self.writer = Thread(target=self.write_logs, name='miniserial-log-writer', daemon=True)
        self.writer.start()

    @staticmethod
    def ports():
        return [{'device': item.device, 'description': item.description, 'hwid': item.hwid}
                for item in sorted(list_ports.comports())]

    def emit(self, direction, data):
        if isinstance(data, str):
            data = data.encode('utf-8')
        stamp = dt.datetime.now(dt.timezone.utc).isoformat()
        with self.condition:
            self.event_sequence += 1
            item = {'sequence': self.event_sequence, 'timestamp': stamp,
                    'direction': direction, 'hex': data.hex()}
            self.events.append(item)
            self.event_bytes += len(data)
            while len(self.events) > self.MAX_EVENTS or self.event_bytes > self.MAX_HISTORY_BYTES:
                self.event_bytes -= len(self.events.popleft()['hex']) // 2
            if direction == 'rx':
                self.rx_bytes += len(data)
            elif direction == 'tx':
                self.tx_bytes += len(data)
            if self.recording_accept:
                self.recording_sequence += 1
                self.pending.append({**item, 'sequence': self.recording_sequence})
                self.pending_bytes += len(data)
            self.condition.notify_all()

    def recording_status(self):
        result = self.recording.status() if self.recording else {
            'active': False, 'directory': str(self.default_directory), 'file': '', 'bytes': 0}
        return {**result, 'active': self.recording_accept, 'error': self.recording_error,
                'pending': len(self.pending), 'pendingBytes': self.pending_bytes}

    def state(self, after=0):
        with self.condition:
            earliest = self.events[0]['sequence'] if self.events else self.event_sequence + 1
            items = []
            size = 0
            for item in self.events:
                if item['sequence'] <= after:
                    continue
                if items and (len(items) >= 256 or size + len(item['hex']) > 1024 * 1024):
                    break
                items.append(item)
                size += len(item['hex'])
            return {'instance': self.instance, 'connected': self.port is not None,
                    'connectedAt': self.connected_at, 'config': self.config, 'error': self.error,
                    'reconnecting': self.reconnecting,
                    'rxBytes': self.rx_bytes, 'txBytes': self.tx_bytes,
                    'events': items, 'cursor': items[-1]['sequence'] if items else self.event_sequence,
                    'earliest': earliest, 'latest': self.event_sequence,
                    'recording': self.recording_status()}

    def start_recording(self, directory, size_mb):
        if not 1 <= size_mb <= 4096:
            raise ValueError('文件大小必须为正数且不超过 4096 MB')
        with self.condition:
            if self.recording_accept:
                return self.recording_status()
            if self.pending or self.writer_busy:
                raise ValueError('上一段日志仍有待写入数据')
            self.recording = self.recording_factory(directory or self.default_directory, min(size_mb, MAX_FILE_MB))
            self.recording_sequence = 0
            self.recording_error = ''
            self.recording_accept = True
            self.condition.notify_all()
            return self.recording_status()

    def stop_recording(self):
        with self.condition:
            self.recording_accept = False
            deadline = time.monotonic() + 10
            while self.pending or self.writer_busy:
                if self.recording_error or time.monotonic() >= deadline:
                    self.recording_accept = True
                    raise OSError(self.recording_error or '日志写入尚未完成')
                self.condition.wait(0.1)
            if self.recording:
                self.recording.stop()
            return self.recording_status()

    def write_logs(self):
        while True:
            with self.condition:
                self.condition.wait_for(lambda: self.pending or self.writer_stop)
                if self.writer_stop and not self.pending:
                    return
                # Let a short burst accumulate, reducing fsync and filesystem overhead.
                self.condition.wait_for(lambda: len(self.pending) >= 256 or self.writer_stop, timeout=0.08)
                batch = list(islice(self.pending, 256))
                recording = self.recording
                self.writer_busy = True
            try:
                status = recording.append(batch)
            except (OSError, ValueError) as error:
                with self.condition:
                    self.recording_error = str(error)
                    self.writer_busy = False
                    self.condition.notify_all()
                    if self.writer_stop:
                        return
                    self.condition.wait(1)
                continue
            with self.condition:
                while self.pending and self.pending[0]['sequence'] <= status['sequence']:
                    self.pending_bytes -= len(self.pending.popleft()['hex']) // 2
                self.recording_error = ''
                self.writer_busy = False
                self.condition.notify_all()

    def check_backlog(self):
        with self.condition:
            return self.pending_bytes < self.MAX_PENDING_BYTES and len(self.pending) < 65536

    def connect(self, config, log_settings, reconnect=False):
        with self.operation:
            if reconnect and (reconnect is not self.reconnect_stop or reconnect.is_set()):
                raise ValueError('重连已取消')
            if self.port:
                raise ValueError('已有串口连接，请先断开')
            if not reconnect:
                self.reconnect_stop.set()
                self.reconnect_stop = Event()
                self.reconnecting = False
            device = config.get('port', '')
            if not device:
                raise ValueError('请选择串口设备')
            flow = config.get('flow', 'None')
            if flow not in ('None', 'RTS/CTS', 'XON/XOFF', 'DSR/DTR'):
                raise ValueError('无效的流控设置')
            port = serial.Serial(port=None, baudrate=int(config['baud']), bytesize=int(config['bits']),
                                 parity=config['parity'], stopbits=float(config['stop']),
                                 timeout=0.05, write_timeout=0, exclusive=True,
                                 rtscts=flow == 'RTS/CTS', xonxoff=flow == 'XON/XOFF',
                                 dsrdtr=flow == 'DSR/DTR')
            port.port = device
            port.dtr = bool(config.get('dtr', True))
            port.rts = bool(config.get('rts', True))
            started_recording = False
            try:
                if not self.recording_accept and not reconnect:
                    self.start_recording(log_settings.get('directory'), int(log_settings.get('sizeMB', 100)))
                    started_recording = True
                port.open()
            except Exception:
                port.close()
                if started_recording:
                    self.stop_recording()
                raise
            with self.condition:
                self.port = port
                self.config = dict(config)
                self.connected_at = time.time() * 1000
                self.error = ''
                self.reconnecting = False
                self.rx_bytes = 0
                self.tx_bytes = 0
            self.reader_stop = Event()
            self.cancel_io = Event()
            self.emit('sys', f'已连接 {device} · {port.baudrate} baud')
            self.reader = Thread(target=self.read_loop, args=(port, self.reader_stop, self.reconnect_stop),
                                 name='miniserial-serial-reader', daemon=True)
            self.reader.start()
            return self.state()

    def read_loop(self, port, stopped, reconnect_event):
        error = ''
        try:
            while not stopped.is_set():
                if not self.check_backlog():
                    error = '日志磁盘写入积压超过限制，串口已断开以保护待写入日志。'
                    break
                data = port.read(4096)
                if data:
                    self.emit('rx', data)
        except (serial.SerialException, OSError) as exc:
            if not stopped.is_set():
                error = f'串口连接异常：{exc}'
        finally:
            if error:
                port.close()
                with self.condition:
                    if self.port is port:
                        self.port = None
                        self.error = error
                self.emit('sys', error)
                if self.config and self.config.get('autoReconnect') and reconnect_event is self.reconnect_stop and not reconnect_event.is_set():
                    with self.condition:
                        self.reconnecting = True
                    Thread(target=self.reconnect_loop, args=(dict(self.config), reconnect_event),
                           name='miniserial-reconnect', daemon=True).start()

    def reconnect_loop(self, config, stopped):
        while not stopped.wait(2):
            if not self.check_backlog():
                continue
            try:
                if stopped is not self.reconnect_stop:
                    return
                self.connect(config, {}, reconnect=stopped)
                return
            except (OSError, ValueError):
                continue

    def disconnect(self):
        self.cancel_io.set()
        with self.operation:
            self.reconnect_stop.set()
            self.reconnecting = False
            port = self.port
            if port is None:
                return self.state()
            self.reader_stop.set()
            if self.reader:
                self.reader.join(timeout=1)
            port.close()
            with self.condition:
                self.port = None
                self.connected_at = None
            self.emit('sys', '串口连接已断开')
            return self.state()

    def send(self, data):
        with self.operation:
            return self.send_locked(data)

    def send_locked(self, data):
        port = self.port
        if port is None:
            raise ValueError('请先连接串口')
        sent = 0
        deadline = time.monotonic() + 5
        while sent < len(data):
            if self.cancel_io.is_set() or port is not self.port or not self.check_backlog():
                raise OSError(f'发送中断，已发送 {sent}/{len(data)} 字节')
            try:
                count = port.write(data[sent:sent + 4096])
            except (serial.SerialException, OSError) as exc:
                raise OSError(f'发送失败，已发送 {sent}/{len(data)} 字节：{exc}') from exc
            if count:
                self.emit('tx', data[sent:sent + count])
                sent += count
                deadline = time.monotonic() + 5
            elif time.monotonic() >= deadline:
                raise OSError(f'串口写入超时，已发送 {sent}/{len(data)} 字节')
            else:
                time.sleep(0.01)
        return sent

    def send_file(self, stream, length):
        # Serialize the whole file with command sends, without loading it into RAM.
        with self.operation:
            sent = 0
            while sent < length:
                chunk = stream.read(min(16384, length - sent))
                if not chunk:
                    raise OSError(f'文件传输中断，已发送 {sent}/{length} 字节')
                sent += self.send_locked(chunk)
            return sent

    def controls(self, data):
        with self.operation:
            if self.port is None:
                raise ValueError('请先连接串口')
            if 'rts' in data:
                self.port.rts = bool(data['rts'])
                self.config['rts'] = self.port.rts
            if 'dtr' in data:
                self.port.dtr = bool(data['dtr'])
                self.config['dtr'] = self.port.dtr
            if data.get('break'):
                self.port.send_break(duration=0.25)
            if 'autoReconnect' in data:
                self.config['autoReconnect'] = bool(data['autoReconnect'])
            return self.state()

    def close(self):
        self.disconnect()
        try:
            self.stop_recording()
        except OSError as error:
            print(f'日志尚未全部写入: {error}', flush=True)
        with self.condition:
            self.writer_stop = True
            self.condition.notify_all()
        self.writer.join(timeout=12)
