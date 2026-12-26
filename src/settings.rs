use encoding_rs::GBK;
use gtk::glib;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SerialConfig {
    pub port: String,
    pub baud: u32,
    pub bits: u8,
    pub parity: String,
    pub stop: String,
    pub flow: String,
    pub dtr: bool,
    pub rts: bool,
    pub reconnect: bool,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port: "/dev/ttyUSB0".into(),
            baud: 115_200,
            bits: 8,
            parity: "N".into(),
            stop: "1".into(),
            flow: "None".into(),
            dtr: true,
            rts: true,
            reconnect: false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LogConfig {
    pub directory: PathBuf,
    pub size_mb: u32,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            directory: glib::home_dir().join("miniserial-logs"),
            size_mb: 100,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub serial: SerialConfig,
    pub logging: LogConfig,
    pub font_size: u32,
    pub encoding: String,
    pub echo: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            serial: SerialConfig::default(),
            logging: LogConfig::default(),
            font_size: 13,
            encoding: "UTF-8".into(),
            echo: false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Payload {
    pub body: String,
    pub format: String,
    pub ending: String,
}

impl Payload {
    pub fn bytes(&self, encoding: &str) -> Result<Vec<u8>, String> {
        if self.body.len() > 256 * 1024 || self.body.contains('\0') {
            return Err("请使用 HEX 或文件发送二进制数据，编辑框上限为 256 KiB".into());
        }
        let ending: &[u8] = match self.ending.as_str() {
            "none" => b"",
            "lf" => b"\n",
            "cr" => b"\r",
            "crlf" => b"\r\n",
            _ => return Err("无效的行尾".into()),
        };
        let mut bytes = match self.format.as_str() {
            "hex" => {
                let digits = self
                    .body
                    .as_bytes()
                    .iter()
                    .copied()
                    .filter(|byte| !byte.is_ascii_whitespace())
                    .collect::<Vec<_>>();
                if !digits.len().is_multiple_of(2) {
                    return Err("HEX 需要成对的十六进制数字".into());
                }
                digits
                    .chunks_exact(2)
                    .map(|pair| {
                        let high = (pair[0] as char).to_digit(16);
                        let low = (pair[1] as char).to_digit(16);
                        high.zip(low)
                            .map(|(high, low)| (high * 16 + low) as u8)
                            .ok_or_else(|| "HEX 只能包含十六进制数字和空白".to_owned())
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
            "text" => encode(&self.body, encoding)?,
            _ => return Err("无效的发送格式".into()),
        };
        bytes.extend_from_slice(ending);
        if bytes.is_empty() {
            return Err("请输入要发送的数据".into());
        }
        Ok(bytes)
    }
}

pub fn encode(text: &str, encoding: &str) -> Result<Vec<u8>, String> {
    match encoding {
        "GBK" => {
            let (result, _, invalid) = GBK.encode(text);
            if invalid {
                Err("内容包含无法用 GBK 编码的字符".into())
            } else {
                Ok(result.into_owned())
            }
        }
        "ASCII" if !text.is_ascii() => Err("内容包含非 ASCII 字符".into()),
        _ => Ok(text.as_bytes().to_vec()),
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Command {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub group: String,
    #[serde(flatten)]
    pub payload: Payload,
}

pub fn default_commands() -> Vec<Command> {
    [
        ("查看系统信息", "系统命令", "uname -a", "lf"),
        ("查看内存", "系统命令", "free -m", "lf"),
        ("查看磁盘空间", "系统命令", "df -h", "lf"),
        ("查看内核日志", "系统命令", "dmesg | tail -20", "lf"),
        ("Flash ID", "硬件调试", "sf probe", "lf"),
        ("读取寄存器", "硬件调试", "devmem 0x10000000", "lf"),
        ("版本查询", "AT 指令", "AT+GMR", "crlf"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, group, body, ending))| Command {
        id: index.to_string(),
        name: name.into(),
        group: group.into(),
        payload: Payload {
            body: body.into(),
            format: "text".into(),
            ending: ending.into(),
        },
    })
    .collect()
}

pub fn load<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> {
    fs::read(glib::user_config_dir().join("miniserial").join(name))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
}

pub fn save(name: &str, data: &impl Serialize) -> io::Result<()> {
    let directory = glib::user_config_dir().join("miniserial");
    fs::create_dir_all(&directory)?;
    write_json(&directory.join(name), data)
}

pub fn write_json(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".miniserial-{}.tmp", glib::uuid_string_random()));
    let result = fs::write(&temporary, serde_json::to_vec_pretty(data)?)
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn expand_home(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        glib::home_dir().join(rest)
    } else {
        path.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_web_command_format_and_binary_endings() {
        let data = r#"{"id":"1","name":"binary","group":"test","body":"00  FF 1b","format":"hex","ending":"crlf"}"#;
        let command: Command = serde_json::from_str(data).unwrap();
        assert_eq!(command.payload.bytes("UTF-8").unwrap(), b"\0\xff\x1b\r\n");
        let payload = Payload {
            body: "中".into(),
            format: "text".into(),
            ending: "lf".into(),
        };
        assert_eq!(payload.bytes("GBK").unwrap(), b"\xd6\xd0\n");
        assert!(payload.bytes("ASCII").is_err());
    }
}
