use crate::{
    recording::{Direction, Event, Recording},
    settings::{LogConfig, SerialConfig},
};
use std::{
    collections::{BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CHUNK: usize = 4096;
pub const DISPLAY_BYTES: usize = 8 * 1024 * 1024;
pub const DISPLAY_RECORDS: usize = 10_000;
const MAX_SENDS: usize = 64;

pub fn devices() -> Vec<String> {
    let mut devices = BTreeSet::new();
    for directory in ["/dev/serial/by-id", "/dev/serial/by-path", "/sys/class/tty"] {
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            let path = if directory == "/sys/class/tty" {
                if !entry.path().join("device/driver").exists() {
                    continue;
                }
                PathBuf::from("/dev").join(entry.file_name())
            } else {
                entry.path()
            };
            if path.exists() {
                devices.insert(path.to_string_lossy().into_owned());
            }
        }
    }
    devices.into_iter().collect()
}

struct Port(File);

impl Port {
    fn open(config: &SerialConfig) -> io::Result<Self> {
        if config.baud == 0 || config.port.trim().is_empty() {
            return Err(io::Error::other("请选择设备并填写正整数波特率"));
        }
        if config.flow == "DSR/DTR" {
            return Err(io::Error::other(
                "Linux 串口接口未提供 DSR/DTR 自动流控，可在设置中手动控制 DTR",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(&config.port)?;
        let fd = file.as_raw_fd();
        ioctl(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) })?;
        ioctl(unsafe { libc::ioctl(fd, libc::TIOCEXCL) })?;
        let port = Self(file);
        let mut tty = std::mem::MaybeUninit::<libc::termios2>::uninit();
        ioctl(unsafe { libc::ioctl(fd, libc::TCGETS2, tty.as_mut_ptr()) })?;
        // TCGETS2 succeeded and initialized the kernel termios2 structure.
        let mut tty = unsafe { tty.assume_init() };
        tty.c_iflag = match config.flow.as_str() {
            "XON/XOFF" => libc::IXON | libc::IXOFF,
            "None" | "RTS/CTS" => 0,
            _ => return Err(io::Error::other("无效的流控设置")),
        };
        tty.c_oflag = 0;
        tty.c_lflag = 0;
        tty.c_cflag = libc::CLOCAL
            | libc::CREAD
            | libc::BOTHER
            | match config.bits {
                5 => libc::CS5,
                6 => libc::CS6,
                7 => libc::CS7,
                8 => libc::CS8,
                _ => return Err(io::Error::other("无效的数据位")),
            };
        tty.c_cflag |= match config.parity.as_str() {
            "N" => 0,
            "E" => libc::PARENB,
            "O" => libc::PARENB | libc::PARODD,
            "M" => libc::PARENB | libc::PARODD | libc::CMSPAR,
            "S" => libc::PARENB | libc::CMSPAR,
            _ => return Err(io::Error::other("无效的校验位")),
        };
        tty.c_cflag |= match config.stop.as_str() {
            "1" => 0,
            "1.5" if config.bits == 5 => libc::CSTOPB,
            "2" if config.bits != 5 => libc::CSTOPB,
            _ => {
                return Err(io::Error::other(
                    "此停止位与数据位组合无法用 Linux 串口接口配置",
                ))
            }
        };
        if config.flow == "RTS/CTS" {
            tty.c_cflag |= libc::CRTSCTS;
        }
        tty.c_ispeed = config.baud;
        tty.c_ospeed = config.baud;
        tty.c_cc[libc::VMIN] = 1;
        tty.c_cc[libc::VTIME] = 0;
        tty.c_cc[libc::VSTART] = 0x11;
        tty.c_cc[libc::VSTOP] = 0x13;
        ioctl(unsafe { libc::ioctl(fd, libc::TCSETS2, &tty) })?;
        let requested = tty.c_cflag;
        ioctl(unsafe { libc::ioctl(fd, libc::TCGETS2, &mut tty) })?;
        let mask =
            libc::CSIZE | libc::CSTOPB | libc::PARENB | libc::PARODD | libc::CMSPAR | libc::CRTSCTS;
        if (requested & mask) != (tty.c_cflag & mask) || tty.c_ospeed != config.baud {
            return Err(io::Error::other("串口驱动未接受所选参数"));
        }
        for (line, active) in [(libc::TIOCM_DTR, config.dtr), (libc::TIOCM_RTS, config.rts)] {
            if line == libc::TIOCM_RTS && config.flow == "RTS/CTS" {
                continue;
            }
            if let Err(error) = port.line(line, active) {
                // Pseudoterminals and some USB adapters do not expose modem pins.
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTTY) | Some(libc::EOPNOTSUPP)
                ) {
                    return Err(error);
                }
            }
        }
        Ok(port)
    }

    fn line(&self, line: libc::c_int, active: bool) -> io::Result<()> {
        let request = if active {
            libc::TIOCMBIS
        } else {
            libc::TIOCMBIC
        };
        ioctl(unsafe { libc::ioctl(self.0.as_raw_fd(), request, &line) })
    }

    fn send_break(&self, active: bool) -> io::Result<()> {
        let request = if active {
            libc::TIOCSBRK
        } else {
            libc::TIOCCBRK
        };
        ioctl(unsafe { libc::ioctl(self.0.as_raw_fd(), request) })
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCNXCL) };
    }
}

fn ioctl(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub enum Request {
    Connect(SerialConfig, LogConfig),
    Disconnect,
    Send(u64, Vec<u8>),
    SendFile(u64, PathBuf),
    Controls {
        dtr: Option<bool>,
        rts: Option<bool>,
        reconnect: bool,
    },
    Break,
    Shutdown,
}

#[derive(Clone, Default)]
pub struct Status {
    pub connected: bool,
    pub reconnecting: bool,
    pub since: Option<Instant>,
    pub rx: u64,
    pub tx: u64,
    pub message: String,
}

pub struct Completion {
    pub id: u64,
    pub result: Result<u64, String>,
}

#[derive(Default)]
struct Output {
    events: VecDeque<Event>,
    bytes: usize,
    skipped: bool,
    completed: VecDeque<Completion>,
    status: Status,
}

pub struct Update {
    pub events: Vec<Event>,
    pub skipped: bool,
    pub completed: Vec<Completion>,
    pub status: Status,
}

pub struct Session {
    commands: SyncSender<Request>,
    wake: UnixStream,
    output: Arc<Mutex<Output>>,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    pub fn spawn(recording: Recording) -> io::Result<Self> {
        let (wake, reader) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        let (commands, inbox) = mpsc::sync_channel(MAX_SENDS);
        let output = Arc::new(Mutex::new(Output::default()));
        let shared = Arc::clone(&output);
        let worker = thread::spawn(move || Worker::new(shared, recording).run(reader, inbox));
        Ok(Self {
            commands,
            wake,
            output,
            worker: Some(worker),
        })
    }

    pub fn post(&self, request: Request) -> Result<(), String> {
        self.commands
            .try_send(request)
            .map_err(|_| "串口工作线程繁忙，请重试".to_owned())?;
        while (&self.wake)
            .write(&[1])
            .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
        {}
        Ok(())
    }

    pub fn update(&self) -> Update {
        let mut output = self.output.lock().unwrap();
        let mut events = Vec::new();
        let mut bytes = 0;
        while let Some(event) = output.events.pop_front() {
            bytes += event.data.len();
            events.push(event);
            if bytes >= 64 * 1024 || events.len() >= 512 {
                break;
            }
        }
        output.bytes -= bytes;
        Update {
            events,
            skipped: std::mem::take(&mut output.skipped),
            completed: output.completed.drain(..).collect(),
            status: output.status.clone(),
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.post(Request::Shutdown);
        let _ = self.wake.shutdown(std::net::Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

enum Source {
    Bytes(Vec<u8>),
    File { file: File, remaining: u64 },
}

struct Transfer {
    id: u64,
    source: Source,
    chunk: Vec<u8>,
    offset: usize,
    sent: u64,
    deadline: Instant,
}

impl Transfer {
    fn new(id: u64, source: Source) -> Self {
        Self {
            id,
            source,
            chunk: Vec::new(),
            offset: 0,
            sent: 0,
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }

    fn prepare(&mut self) -> io::Result<bool> {
        if self.offset < self.chunk.len() {
            return Ok(true);
        }
        self.offset = 0;
        match &mut self.source {
            Source::Bytes(bytes) => self.chunk = std::mem::take(bytes),
            Source::File { file, remaining } => {
                if *remaining == 0 {
                    self.chunk.clear();
                    return Ok(false);
                }
                self.chunk
                    .resize((*remaining).min(CHUNK as u64) as usize, 0);
                let length = loop {
                    match file.read(&mut self.chunk) {
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        result => break result?,
                    }
                };
                if length == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "文件在发送期间缩短",
                    ));
                }
                *remaining -= length as u64;
                self.chunk.truncate(length);
            }
        }
        Ok(!self.chunk.is_empty())
    }
}

struct Worker {
    output: Arc<Mutex<Output>>,
    recording: Recording,
    port: Option<Port>,
    config: Option<SerialConfig>,
    status: Status,
    sends: VecDeque<Transfer>,
    reconnect_at: Option<Instant>,
    break_until: Option<Instant>,
}

impl Worker {
    fn new(output: Arc<Mutex<Output>>, recording: Recording) -> Self {
        Self {
            output,
            recording,
            port: None,
            config: None,
            status: Status::default(),
            sends: VecDeque::new(),
            reconnect_at: None,
            break_until: None,
        }
    }

    fn run(mut self, mut wake: UnixStream, inbox: Receiver<Request>) {
        loop {
            let mut poll = [
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.port.as_ref().map_or(-1, |port| port.0.as_raw_fd()),
                    events: libc::POLLIN
                        | if self.sends.is_empty() || self.break_until.is_some() {
                            0
                        } else {
                            libc::POLLOUT
                        },
                    revents: 0,
                },
            ];
            let deadline = [
                self.reconnect_at,
                self.break_until,
                self.sends
                    .front()
                    .filter(|_| self.break_until.is_none())
                    .map(|send| send.deadline),
            ]
            .into_iter()
            .flatten()
            .min();
            let timeout = deadline.map_or(-1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32
                    + 1
            });
            let result =
                unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as libc::nfds_t, timeout) };
            if result == -1 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                self.disconnect(Some("串口轮询失败".into()));
                return;
            }
            let request_ready = poll[0].revents != 0;
            if request_ready {
                if poll[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    break;
                }
                let mut buffer = [0; 128];
                while wake.read(&mut buffer).is_ok_and(|count| count > 0) {}
                while let Ok(request) = inbox.try_recv() {
                    if matches!(request, Request::Shutdown) {
                        self.disconnect(None);
                        return;
                    }
                    self.request(request);
                }
            }
            self.deadlines();
            // A request can replace the port, invalidating events from the previous poll.
            if !request_ready {
                let events = poll[1].revents;
                if events & libc::POLLIN != 0 {
                    if let Err(error) = self.read() {
                        self.disconnect(Some(error));
                    }
                }
                if events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                    && self.port.is_some()
                {
                    self.disconnect(Some("串口设备已断开".into()));
                }
                if events & libc::POLLOUT != 0 && self.port.is_some() && self.break_until.is_none()
                {
                    self.write();
                }
            }
        }
        self.disconnect(None);
    }

    fn request(&mut self, request: Request) {
        match request {
            Request::Connect(config, log) => {
                if self.port.is_some() {
                    return;
                }
                self.reconnect_at = None;
                self.status.reconnecting = false;
                match Port::open(&config) {
                    Ok(port) => {
                        if let Err(error) = self.recording.start(log) {
                            self.message(error);
                            return;
                        }
                        self.attach(port, config);
                    }
                    Err(error) => self.message(format!("连接失败：{error}")),
                }
            }
            Request::Disconnect => self.disconnect(None),
            Request::Send(id, data) => self.enqueue(id, Ok(Source::Bytes(data))),
            Request::SendFile(id, path) => {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(path)
                    .and_then(|file| {
                        let metadata = file.metadata()?;
                        if metadata.is_file() {
                            Ok(Source::File {
                                file,
                                remaining: metadata.len(),
                            })
                        } else {
                            Err(io::Error::other("请选择普通文件"))
                        }
                    });
                self.enqueue(id, file);
            }
            Request::Controls {
                dtr,
                rts,
                reconnect,
            } => {
                if let Some(config) = self.config.as_mut() {
                    config.reconnect = reconnect;
                    if let Some(port) = &self.port {
                        let result = (|| -> io::Result<()> {
                            if let Some(dtr) = dtr {
                                port.line(libc::TIOCM_DTR, dtr)?;
                                config.dtr = dtr;
                            }
                            if let Some(rts) = rts {
                                if config.flow == "RTS/CTS" {
                                    return Err(io::Error::other("RTS 由硬件流控接管"));
                                }
                                port.line(libc::TIOCM_RTS, rts)?;
                                config.rts = rts;
                            }
                            Ok(())
                        })();
                        if let Err(error) = result {
                            self.message(format!("设置控制信号失败：{error}"));
                        }
                    }
                }
                if !reconnect && self.status.reconnecting {
                    self.disconnect(None);
                }
            }
            Request::Break => {
                if let Some(port) = &self.port {
                    match port.send_break(true) {
                        Ok(()) => {
                            self.break_until = Some(Instant::now() + Duration::from_millis(250))
                        }
                        Err(error) => self.message(format!("BREAK 发送失败：{error}")),
                    }
                }
            }
            Request::Shutdown => {}
        }
    }

    fn attach(&mut self, port: Port, config: SerialConfig) {
        let message = format!("已连接 {} · {} baud", config.port, config.baud);
        self.status = Status {
            connected: true,
            since: Some(Instant::now()),
            ..Status::default()
        };
        self.port = Some(port);
        self.config = Some(config);
        self.message(message);
    }

    fn disconnect(&mut self, error: Option<String>) {
        let was_live = self.port.is_some() || self.status.reconnecting;
        if let Some(port) = self.port.take() {
            if self.break_until.take().is_some() {
                let _ = port.send_break(false);
            }
        }
        self.reconnect_at = None;
        self.status.connected = false;
        self.status.since = None;
        self.status.reconnecting =
            error.is_some() && self.config.as_ref().is_some_and(|config| config.reconnect);
        if self.status.reconnecting {
            self.reconnect_at = Some(Instant::now() + Duration::from_secs(2));
        }
        while let Some(send) = self.sends.pop_front() {
            self.complete(send.id, Err(format!("发送中断，已发送 {} 字节", send.sent)));
        }
        if was_live {
            self.message(error.unwrap_or_else(|| "串口连接已断开".into()));
        }
    }

    fn deadlines(&mut self) {
        let now = Instant::now();
        if self.break_until.is_some_and(|deadline| now >= deadline) {
            self.break_until = None;
            if let Some(port) = &self.port {
                let _ = port.send_break(false);
            }
        }
        if self.reconnect_at.is_some_and(|deadline| now >= deadline) {
            self.reconnect_at = Some(now + Duration::from_secs(2));
            if self.recording.has_room() {
                if let Some(config) = self.config.clone() {
                    if let Ok(port) = Port::open(&config) {
                        self.reconnect_at = None;
                        self.attach(port, config);
                    }
                }
            }
        }
        if self.break_until.is_none() && self.sends.front().is_some_and(|send| now >= send.deadline)
        {
            let send = self.sends.pop_front().unwrap();
            self.complete(
                send.id,
                Err(format!("串口写入超时，已发送 {} 字节", send.sent)),
            );
            self.start_next_send();
        }
    }

    fn message(&mut self, message: String) {
        self.status.message.clone_from(&message);
        self.emit(Direction::System, message.as_bytes());
    }

    fn enqueue(&mut self, id: u64, source: io::Result<Source>) {
        let result = if self.port.is_none() {
            Err("请先连接串口".into())
        } else if self.sends.len() >= MAX_SENDS {
            Err("待发送队列已满".into())
        } else {
            source.map_err(|error| error.to_string())
        };
        match result {
            Ok(source) => self.sends.push_back(Transfer::new(id, source)),
            Err(error) => self.complete(id, Err(error)),
        }
    }

    fn complete(&self, id: u64, result: Result<u64, String>) {
        let mut output = self.output.lock().unwrap();
        if output.completed.len() == MAX_SENDS * 2 {
            output.completed.pop_front();
        }
        output.completed.push_back(Completion { id, result });
    }

    fn start_next_send(&mut self) {
        if let Some(send) = self.sends.front_mut() {
            send.deadline = Instant::now() + Duration::from_secs(5);
        }
    }

    fn emit(&mut self, direction: Direction, data: &[u8]) {
        match direction {
            Direction::Rx => self.status.rx += data.len() as u64,
            Direction::Tx => self.status.tx += data.len() as u64,
            Direction::System => {}
        }
        let event = Event::new(direction, data);
        self.recording.push(&event);
        let mut output = self.output.lock().unwrap();
        output.status.clone_from(&self.status);
        output.bytes += event.data.len();
        output.events.push_back(event);
        while output.bytes > DISPLAY_BYTES || output.events.len() > DISPLAY_RECORDS {
            output.bytes -= output.events.pop_front().unwrap().data.len();
            output.skipped = true;
        }
    }

    fn read(&mut self) -> Result<(), String> {
        let mut buffer = [0; CHUNK];
        for _ in 0..8 {
            if !self.recording.has_room() {
                return Err("日志写入积压超限，串口已断开".into());
            }
            match self.port.as_mut().unwrap().0.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(length) => self.emit(Direction::Rx, &buffer[..length]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(format!("串口读取失败：{error}")),
            }
        }
        Ok(())
    }

    fn write(&mut self) {
        for _ in 0..8 {
            if !self.recording.has_room() {
                self.disconnect(Some("日志写入积压超限，串口已断开".into()));
                return;
            }
            let Some(mut send) = self.sends.pop_front() else {
                return;
            };
            let next = send.prepare().and_then(|has_data| {
                if !has_data {
                    return Ok(None);
                }
                let end = (send.offset + CHUNK).min(send.chunk.len());
                self.port
                    .as_mut()
                    .unwrap()
                    .0
                    .write(&send.chunk[send.offset..end])
                    .map(Some)
            });
            match next {
                Ok(None) => {
                    self.complete(send.id, Ok(send.sent));
                    self.start_next_send();
                }
                Ok(Some(0)) => {
                    self.sends.push_front(send);
                    break;
                }
                Ok(Some(count)) => {
                    self.emit(Direction::Tx, &send.chunk[send.offset..send.offset + count]);
                    send.offset += count;
                    send.sent += count as u64;
                    send.deadline = Instant::now() + Duration::from_secs(5);
                    self.sends.push_front(send);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    self.sends.push_front(send);
                    break;
                }
                Err(error) => {
                    self.complete(
                        send.id,
                        Err(format!("发送失败，已发送 {} 字节：{error}", send.sent)),
                    );
                    self.start_next_send();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_exact_bytes_across_a_pty() {
        let mut master = 0;
        let mut slave = 0;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        use std::os::fd::FromRawFd;
        let mut master = unsafe { File::from_raw_fd(master) };
        let _slave = unsafe { File::from_raw_fd(slave) };
        let port = fs::read_link(format!("/proc/self/fd/{slave}"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut port = Port::open(&SerialConfig {
            port,
            baud: 123_456,
            ..SerialConfig::default()
        })
        .unwrap();
        let raw = b"\0\x1b\r\n\xff";
        master.write_all(raw).unwrap();
        let mut bytes = [0; 5];
        port.0.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, raw);
        port.0.write_all(raw).unwrap();
        master.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, raw);
    }

    #[test]
    fn streams_a_file_before_the_next_queued_send() {
        use std::os::fd::FromRawFd;
        let mut master = 0;
        let mut slave = 0;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let _slave = unsafe { File::from_raw_fd(slave) };
        let port = fs::read_link(format!("/proc/self/fd/{slave}"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        ioctl(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) }).unwrap();

        let directory = std::env::temp_dir().join(format!(
            "miniserial-transfer-{}",
            gtk::glib::uuid_string_random()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("payload.bin");
        let payload = (0..131_072)
            .map(|offset| (offset % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(&path, &payload).unwrap();
        let (recording, writer) = Recording::spawn();
        let mut session = Session::spawn(recording.clone()).unwrap();
        let config = SerialConfig {
            port,
            ..SerialConfig::default()
        };
        session
            .post(Request::Connect(
                config,
                LogConfig {
                    directory: directory.clone(),
                    size_mb: 1,
                },
            ))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.update().status.connected {
            assert!(Instant::now() < deadline, "serial port did not connect");
            thread::sleep(Duration::from_millis(2));
        }

        session.post(Request::SendFile(10, path)).unwrap();
        session
            .post(Request::Send(11, b"after-file".to_vec()))
            .unwrap();
        let mut received = Vec::new();
        let mut buffer = [0; CHUNK];
        while received.len() < payload.len() + b"after-file".len() {
            assert!(Instant::now() < deadline, "serial output did not drain");
            match master.read(&mut buffer) {
                Ok(count) => received.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(&received[..payload.len()], &payload);
        assert_eq!(&received[payload.len()..], b"after-file");
        session.shutdown();
        recording.shutdown();
        writer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
}
