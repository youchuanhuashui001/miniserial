use crate::{
    recording::{hex, Direction, Event},
    serial::{DISPLAY_BYTES, DISPLAY_RECORDS},
};
use encoding_rs::{Decoder, GBK, UTF_8};
use std::collections::VecDeque;

pub const TEXT_LIMIT: i32 = 640_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Terminal,
    Text,
    Hex,
}

struct Entry {
    event: Event,
    text: String,
}

#[derive(Clone, Copy, Default)]
enum Ansi {
    #[default]
    Ground,
    Escape,
    Csi,
    String,
    StringEscape,
}

impl Ansi {
    fn strip(&mut self, input: &str) -> String {
        let mut result = String::new();
        for ch in input.chars() {
            *self = match (*self, ch) {
                (Self::Ground, '\x1b') => Self::Escape,
                (Self::Ground, '\u{9b}') => Self::Csi,
                (Self::Ground, '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}') => {
                    Self::String
                }
                (Self::Ground, _) => {
                    if !ch.is_control() || matches!(ch, '\r' | '\n' | '\t') {
                        result.push(ch);
                    }
                    Self::Ground
                }
                (Self::Escape, '[') => Self::Csi,
                (Self::Escape, ']' | 'P' | '^' | '_' | 'X') => Self::String,
                (Self::Escape, '\x20'..='\x2f') => Self::Escape,
                (Self::Escape, _) => Self::Ground,
                (Self::Csi, '\x1b') => Self::Escape,
                (Self::Csi, '\x40'..='\x7e') => Self::Ground,
                (Self::Csi, _) => Self::Csi,
                (Self::String, '\x07' | '\u{9c}') | (Self::StringEscape, '\\') => Self::Ground,
                (Self::String, '\x1b') => Self::StringEscape,
                (Self::String | Self::StringEscape, _) => Self::String,
            };
        }
        result
    }
}

struct Stream {
    decoder: Decoder,
    ansi: Ansi,
}

impl Stream {
    fn new(encoding: &str) -> Self {
        Self {
            decoder: (if encoding == "GBK" { GBK } else { UTF_8 })
                .new_decoder_without_bom_handling(),
            ansi: Ansi::Ground,
        }
    }

    fn decode(&mut self, data: &[u8], encoding: &str) -> String {
        if encoding == "ASCII" {
            return data
                .iter()
                .map(|byte| {
                    if byte.is_ascii() {
                        *byte as char
                    } else {
                        '�'
                    }
                })
                .collect();
        }
        let mut text =
            String::with_capacity(self.decoder.max_utf8_buffer_length(data.len()).unwrap_or(0));
        let (result, read, _) = self.decoder.decode_to_string(data, &mut text, false);
        debug_assert_eq!(
            (result, read),
            (encoding_rs::CoderResult::InputEmpty, data.len())
        );
        text
    }
}

pub struct Display {
    entries: VecDeque<Entry>,
    bytes: usize,
    encoding: String,
    rx: Stream,
    tx: Stream,
}

impl Display {
    pub fn new(encoding: &str) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            encoding: encoding.into(),
            rx: Stream::new(encoding),
            tx: Stream::new(encoding),
        }
    }

    pub fn add(
        &mut self,
        event: Event,
        terminal: &mut Vec<u8>,
        echo: bool,
        output: Option<(&mut String, View, bool, bool)>,
    ) {
        let text = match event.direction {
            Direction::System => String::from_utf8_lossy(&event.data).into_owned(),
            direction => {
                let stream = if direction == Direction::Rx {
                    &mut self.rx
                } else {
                    &mut self.tx
                };
                let decoded = stream.decode(&event.data, &self.encoding);
                if direction == Direction::Rx || echo {
                    terminal.extend_from_slice(if self.encoding == "UTF-8" {
                        &event.data
                    } else {
                        decoded.as_bytes()
                    });
                }
                stream.ansi.strip(&decoded)
            }
        };
        self.bytes += event.data.len() + text.len();
        let entry = Entry { event, text };
        if let Some((output, view, time, direction)) = output {
            Self::format(&entry, view, time, direction, output);
        }
        self.entries.push_back(entry);
        while self.bytes > DISPLAY_BYTES || self.entries.len() > DISPLAY_RECORDS {
            let removed = self.entries.pop_front().unwrap();
            self.bytes -= removed.event.data.len() + removed.text.len();
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
        self.reset_streams();
    }

    pub fn reset_streams(&mut self) {
        self.rx = Stream::new(&self.encoding);
        self.tx = Stream::new(&self.encoding);
    }

    pub fn change_encoding(&mut self, encoding: &str) {
        if self.encoding == encoding {
            return;
        }
        let mut replacement = Self::new(encoding);
        let mut terminal = Vec::new();
        for entry in self.entries.drain(..) {
            replacement.add(entry.event, &mut terminal, false, None);
            terminal.clear();
        }
        *self = replacement;
    }

    pub fn render(&self, view: View, time: bool, direction: bool, full: bool) -> String {
        let mut output = String::new();
        let limit = if full {
            self.entries.len()
        } else {
            let mut budget = TEXT_LIMIT as usize / 4;
            self.entries
                .iter()
                .rev()
                .take_while(|entry| {
                    let cost = entry.event.data.len().max(entry.text.len()) + 40;
                    let fits = budget > cost;
                    budget = budget.saturating_sub(cost);
                    fits
                })
                .count()
        };
        for entry in self
            .entries
            .iter()
            .skip(self.entries.len().saturating_sub(limit))
        {
            Self::format(entry, view, time, direction, &mut output);
        }
        output
    }

    fn format(entry: &Entry, view: View, time: bool, direction: bool, output: &mut String) {
        use std::fmt::Write;
        if time {
            let _ = write!(output, "{}  ", entry.event.time.format("%H:%M:%S%.3f"));
        }
        if direction {
            let _ = write!(output, "{}  ", entry.event.direction.label());
        }
        if view == View::Hex && entry.event.direction != Direction::System {
            output.push_str(&hex(&entry.event.data, true));
        } else {
            output.push_str(&entry.text);
        }
        if !output.ends_with('\n') {
            output.push('\n');
        }
    }
}
