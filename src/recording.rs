use crate::settings::{expand_home, LogConfig};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use gtk::glib;
use serde::Serialize;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MIB: u64 = 1024 * 1024;
pub const RETENTION_LIMIT: u64 = 300 * MIB;
const QUEUE_BYTES: usize = 32 * 1024 * 1024;
const QUEUE_RECORDS: usize = 16_384;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Rx,
    Tx,
    System,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rx => "RX",
            Self::Tx => "TX",
            Self::System => "SYS",
        }
    }
}

#[derive(Clone)]
pub struct Event {
    pub time: DateTime<Local>,
    pub direction: Direction,
    pub data: Arc<[u8]>,
}

impl Event {
    pub fn new(direction: Direction, data: impl Into<Arc<[u8]>>) -> Self {
        Self {
            time: Local::now(),
            direction,
            data: data.into(),
        }
    }
}

pub fn hex(data: &[u8], spaced: bool) -> String {
    let digits = if spaced {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut hex = String::with_capacity(data.len() * if spaced { 3 } else { 2 });
    for (index, byte) in data.iter().enumerate() {
        if spaced && index != 0 {
            hex.push(' ');
        }
        hex.push(digits[(byte >> 4) as usize] as char);
        hex.push(digits[(byte & 0xf) as usize] as char);
    }
    hex
}

#[derive(Clone, Default)]
pub struct Status {
    pub active: bool,
    pub draining: bool,
    pub file: PathBuf,
    pub written: u64,
    pub retained: u64,
    pub error: String,
}

#[derive(Default)]
struct Queue {
    request: Option<LogConfig>,
    events: VecDeque<Event>,
    bytes: usize,
    status: Status,
    stop_at: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct Recording(Arc<(Mutex<Queue>, Condvar)>);

impl Recording {
    pub fn spawn() -> (Self, JoinHandle<()>) {
        let recording = Self::default();
        let worker = recording.clone();
        let thread = thread::spawn(move || worker.write_loop());
        (recording, thread)
    }

    pub fn status(&self) -> Status {
        self.0 .0.lock().unwrap().status.clone()
    }

    pub fn start(&self, config: LogConfig) -> Result<(), String> {
        let mut queue = self.0 .0.lock().unwrap();
        if queue.status.active {
            return Ok(());
        }
        if queue.status.draining {
            return Err("上一段日志正在收尾".into());
        }
        if !(1..=300).contains(&config.size_mb) || config.directory.as_os_str().is_empty() {
            return Err("请填写日志目录和 1–300 MiB 的单文件大小".into());
        }
        queue.status = Status {
            active: true,
            ..Status::default()
        };
        queue.request = Some(config);
        self.0 .1.notify_one();
        Ok(())
    }

    pub fn stop(&self) {
        let mut queue = self.0 .0.lock().unwrap();
        if queue.status.active {
            queue.status.active = false;
            queue.status.draining = true;
            self.0 .1.notify_one();
        }
    }

    pub fn shutdown(&self) {
        let mut queue = self.0 .0.lock().unwrap();
        queue.stop_at = Some(Instant::now() + Duration::from_secs(5));
        queue.status.active = false;
        self.0 .1.notify_one();
    }

    pub fn has_room(&self) -> bool {
        let queue = self.0 .0.lock().unwrap();
        !queue.status.active
            || (queue.bytes + 4096 <= QUEUE_BYTES && queue.events.len() < QUEUE_RECORDS)
    }

    pub fn push(&self, event: &Event) {
        let mut queue = self.0 .0.lock().unwrap();
        if queue.status.active
            && queue.bytes + event.data.len() <= QUEUE_BYTES
            && queue.events.len() < QUEUE_RECORDS
        {
            queue.bytes += event.data.len();
            queue.events.push_back(event.clone());
            self.0 .1.notify_one();
        }
    }

    fn write_loop(&self) {
        let (lock, wake) = &*self.0;
        let mut writer: Option<Writer> = None;
        loop {
            let mut queue = lock.lock().unwrap();
            while queue.request.is_none()
                && queue.events.is_empty()
                && !queue.status.draining
                && queue.stop_at.is_none()
            {
                queue = wake.wait(queue).unwrap();
            }
            if queue
                .stop_at
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                eprintln!(
                    "日志写入超时，尚有 {} 条待写记录：{}",
                    queue.events.len(),
                    queue.status.error
                );
                return;
            }
            let request = queue.request.take();
            if request.is_some() {
                writer = None;
            }
            if let Some(config) = request {
                writer = Some(Writer::new(config));
            }
            if queue.events.is_empty() && (!queue.status.active || queue.stop_at.is_some()) {
                writer = None;
                queue.status.draining = false;
                if queue.stop_at.is_some() {
                    return;
                }
                continue;
            }
            if queue.events.len() < 64 && queue.status.active {
                queue = wake
                    .wait_timeout_while(queue, Duration::from_millis(60), |queue| {
                        queue.status.active && queue.events.len() < 64
                    })
                    .unwrap()
                    .0;
            }
            let events = queue.events.iter().take(64).cloned().collect::<Vec<_>>();
            drop(queue);
            let Some(writer) = writer.as_mut() else {
                continue;
            };
            let result = writer.append(&events);
            let mut queue = lock.lock().unwrap();
            while let Some(event) = queue.events.front() {
                if writer.acknowledged == 0 {
                    break;
                }
                queue.bytes -= event.data.len();
                queue.events.pop_front();
                writer.acknowledged -= 1;
            }
            queue.status.written = writer.total;
            queue.status.retained = writer.retained;
            if let Some(file) = &writer.file {
                queue.status.file.clone_from(&file.path);
            }
            queue.status.error = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            if result.is_err() {
                let _wait = wake
                    .wait_timeout_while(queue, Duration::from_secs(1), |queue| {
                        queue
                            .stop_at
                            .is_none_or(|deadline| Instant::now() < deadline)
                    })
                    .unwrap();
            }
        }
    }
}

struct LogFile {
    path: PathBuf,
    stream: File,
    day: String,
    size: u64,
}

struct Writer {
    directory: PathBuf,
    limit: u64,
    id: String,
    part: u32,
    file: Option<LogFile>,
    total: u64,
    retained: u64,
    sequence: u64,
    acknowledged: usize,
}

#[derive(Serialize)]
struct Record<'a> {
    timestamp: &'a str,
    direction: &'a str,
    sequence: u64,
    text: &'a str,
    hex: &'a str,
}

impl Writer {
    fn new(config: LogConfig) -> Self {
        let id = glib::uuid_string_random().replace('-', "")[..12].to_owned();
        Self {
            directory: expand_home(&config.directory),
            limit: config.size_mb as u64 * MIB,
            id,
            part: 0,
            file: None,
            total: 0,
            retained: 0,
            sequence: 0,
            acknowledged: 0,
        }
    }

    fn append(&mut self, events: &[Event]) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let _guard = open_lock(&self.directory.join(".miniserial-retention.lock"))?;
        if self.file.is_none() {
            self.rotate(
                events
                    .first()
                    .map(|event| event.time.date_naive().to_string())
                    .unwrap_or_else(|| Local::now().date_naive().to_string()),
            )?;
            self.retained = prune(&self.directory, 0)?;
        }
        let mut batch = Vec::new();
        let mut count = 0;
        let mut line = Vec::new();
        for event in events {
            let date = event.time.date_naive().to_string();
            let stamp = event
                .time
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Micros, false);
            line.clear();
            serde_json::to_writer(
                &mut line,
                &Record {
                    timestamp: &stamp,
                    direction: event.direction.label(),
                    sequence: self.sequence + count as u64 + 1,
                    text: &String::from_utf8_lossy(&event.data),
                    hex: &hex(&event.data, false),
                },
            )?;
            line.push(b'\n');
            let current = self.file.as_ref().unwrap();
            if date.as_str() > current.day.as_str()
                || current.size + (batch.len() + line.len()) as u64 > self.limit
            {
                let day = current.day.clone().max(date);
                self.commit(&batch, count)?;
                batch.clear();
                count = 0;
                self.rotate(day)?;
            }
            batch.extend_from_slice(&line);
            count += 1;
        }
        self.commit(&batch, count)
    }

    fn rotate(&mut self, day: String) -> io::Result<()> {
        let part = match &self.file {
            Some(file) if file.day == day => self.part + 1,
            _ => 1,
        };
        let path = self
            .directory
            .join(format!("miniserial-{day}-{}-{part:04}.jsonl", self.id));
        let stream = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        flock(&stream, libc::LOCK_EX | libc::LOCK_NB)?;
        self.file = Some(LogFile {
            path,
            stream,
            day,
            size: 0,
        });
        self.part = part;
        Ok(())
    }

    fn commit(&mut self, bytes: &[u8], count: usize) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let retained = prune(&self.directory, bytes.len() as u64)?;
        let file = self.file.as_mut().unwrap();
        if file.stream.metadata()?.len() != file.size {
            file.stream.set_len(file.size)?;
        }
        if let Err(error) = file
            .stream
            .write_all(bytes)
            .and_then(|()| file.stream.sync_data())
        {
            file.stream.set_len(file.size)?;
            return Err(error);
        }
        file.size += bytes.len() as u64;
        self.total += bytes.len() as u64;
        self.retained = retained + bytes.len() as u64;
        self.sequence += count as u64;
        self.acknowledged += count;
        Ok(())
    }
}

fn flock(file: &File, flags: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("日志锁须为普通文件"));
    }
    flock(&file, libc::LOCK_EX | libc::LOCK_NB)?;
    Ok(file)
}

fn is_log_name(name: &str) -> bool {
    let Some(name) = name
        .strip_prefix("miniserial-")
        .and_then(|name| name.strip_suffix(".jsonl"))
    else {
        return false;
    };
    let mut parts = name.split('-');
    let digits = |part: Option<&str>, length| {
        part.is_some_and(|part| {
            part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    digits(parts.next(), 4)
        && digits(parts.next(), 2)
        && digits(parts.next(), 2)
        && parts.next().is_some_and(|id| {
            id.len() == 12
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        && parts
            .next()
            .is_some_and(|part| part.len() >= 4 && part.bytes().all(|byte| byte.is_ascii_digit()))
        && parts.next().is_none()
}

fn prune(directory: &Path, incoming: u64) -> io::Result<u64> {
    let mut files = Vec::new();
    let mut total = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(is_log_name) {
            continue;
        }
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() {
            total += metadata.len();
            files.push((metadata, entry.path()));
        }
    }
    files.sort_unstable_by(|(a, pa), (b, pb)| {
        (a.mtime(), a.mtime_nsec(), pa).cmp(&(b.mtime(), b.mtime_nsec(), pb))
    });
    for (metadata, path) in files {
        if total + incoming <= RETENTION_LIMIT {
            break;
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total -= metadata.len();
                continue;
            }
            Err(error) => return Err(error),
        };
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        }
        let current = fs::symlink_metadata(&path)?;
        if current.ino() == metadata.ino() && current.dev() == metadata.dev() {
            fs::remove_file(path)?;
            total -= metadata.len();
        }
    }
    if total + incoming > RETENTION_LIMIT {
        return Err(io::Error::other("日志目录配额不足，已有日志仍在写入"));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_without_losing_sequence_or_binary_data() {
        let directory =
            std::env::temp_dir().join(format!("miniserial-test-{}", glib::uuid_string_random()));
        let mut writer = Writer::new(LogConfig {
            directory: directory.clone(),
            size_mb: 1,
        });
        let data = Arc::<[u8]>::from([0, 0xff, 0x1b, 0x0a].repeat(1024));
        let events = (0..110)
            .map(|_| Event::new(Direction::Rx, data.clone()))
            .collect::<Vec<_>>();
        writer.append(&events).unwrap();
        assert_eq!(writer.acknowledged, events.len());
        drop(writer);
        let mut files = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .collect::<Vec<_>>();
        files.sort_unstable();
        assert!(files.len() > 1);
        let mut sequence = 0;
        for path in files {
            assert!(fs::metadata(&path).unwrap().len() <= MIB);
            for line in fs::read_to_string(path).unwrap().lines() {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                sequence += 1;
                assert_eq!(record["sequence"], sequence);
                assert_eq!(record["hex"], hex(&data, false));
            }
        }
        assert_eq!(sequence as usize, events.len());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn retention_protects_active_and_unrelated_files() {
        let directory =
            std::env::temp_dir().join(format!("miniserial-test-{}", glib::uuid_string_random()));
        fs::create_dir_all(&directory).unwrap();
        let active = directory.join("miniserial-2024-01-01-000000000001-0001.jsonl");
        let expired = directory.join("miniserial-2024-01-02-000000000002-0001.jsonl");
        let unrelated = directory.join("device-capture.jsonl");
        let open = File::create(&active).unwrap();
        open.set_len(180 * MIB).unwrap();
        open.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        flock(&open, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        File::create(&expired).unwrap().set_len(180 * MIB).unwrap();
        File::create(&unrelated)
            .unwrap()
            .set_len(400 * MIB)
            .unwrap();
        assert_eq!(prune(&directory, 1).unwrap(), 180 * MIB);
        assert!(active.exists());
        assert!(!expired.exists());
        assert!(unrelated.exists());
        drop(open);
        fs::remove_dir_all(directory).unwrap();
    }
}
