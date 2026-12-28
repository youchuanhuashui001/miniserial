use crate::{
    display::{Display, View, TEXT_LIMIT},
    recording::{Recording, RETENTION_LIMIT},
    serial::{self, Request, Session},
    settings::{self, Command, Payload, SerialConfig, Settings},
    terminal::Terminal,
};
use gtk::{
    gdk, glib,
    prelude::*,
    Box as GtkBox, Button, CheckButton, ComboBoxText, Entry, Label,
    Orientation::{Horizontal, Vertical},
    PolicyType, ResponseType, ScrolledWindow, TextBuffer, TextView,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::PathBuf,
    rc::Rc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

const BAUDS: &[&str] = &[
    "9600", "19200", "38400", "57600", "115200", "230400", "460800", "921600", "1000000",
    "1500000", "2000000", "3000000", "4000000",
];
const FORMATS: &[(&str, &str)] = &[("text", "文本"), ("hex", "HEX")];
const ENDINGS: &[(&str, &str)] = &[
    ("none", "None"),
    ("lf", "LF"),
    ("cr", "CR"),
    ("crlf", "CRLF"),
];

macro_rules! on {
    ($ui:expr, $widget:expr, $signal:ident, |$this:ident $(, $arg:tt)*| $action:expr) => {{
        let weak = Rc::downgrade($ui);
        $widget.$signal(move |$($arg),*| if let Some($this) = weak.upgrade() { $action });
    }};
}

struct Fields {
    port: ComboBoxText,
    baud: ComboBoxText,
    bits: ComboBoxText,
    parity: ComboBoxText,
    stop: ComboBoxText,
    flow: ComboBoxText,
    connect: Button,
    refresh: Button,
    status: Label,
}

struct InFlight {
    payload: Payload,
    clear: bool,
}
struct Repeat {
    bytes: Vec<u8>,
    interval: Duration,
    next: Instant,
    waiting: bool,
}

pub struct Ui {
    app: gtk::Application,
    window: gtk::ApplicationWindow,
    settings: RefCell<Settings>,
    fields: Fields,
    session: RefCell<Session>,
    recording: Recording,
    writer: RefCell<Option<JoinHandle<()>>>,
    serial_status: RefCell<serial::Status>,
    notice: Label,
    traffic: Label,
    status_bar: Label,
    record_button: Button,
    terminal: Terminal,
    display: RefCell<Display>,
    output: TextView,
    stack: gtk::Stack,
    search: gtk::SearchEntry,
    times: CheckButton,
    directions: CheckButton,
    wrap: CheckButton,
    scroll: CheckButton,
    pause_button: Button,
    paused: Cell<bool>,
    view: Cell<View>,
    composer: TextView,
    format: ComboBoxText,
    ending: ComboBoxText,
    interval: gtk::SpinButton,
    repeat_button: CheckButton,
    repeat: RefCell<Option<Repeat>>,
    commands: RefCell<Vec<Command>>,
    command_list: GtkBox,
    command_filter: gtk::SearchEntry,
    history: RefCell<Vec<Payload>>,
    next_id: Cell<u64>,
    composer_pending: RefCell<Option<(u64, InFlight)>>,
    file_pending: Cell<Option<u64>>,
    file_button: Button,
    updating: Cell<bool>,
}

impl Ui {
    pub fn new(
        app: &gtk::Application,
        device: Option<String>,
        baud: Option<u32>,
    ) -> io::Result<Rc<Self>> {
        let mut config: Settings = settings::load("settings.json").unwrap_or_default();
        let auto_connect = device.is_some();
        if let Some(device) = device {
            config.serial.port = device;
        }
        if let Some(baud) = baud {
            config.serial.baud = baud;
        }
        let (recording, writer) = Recording::spawn();
        let session = match Session::spawn(recording.clone()) {
            Ok(session) => session,
            Err(error) => {
                recording.shutdown();
                let _ = writer.join();
                return Err(error);
            }
        };
        let window = gtk::ApplicationWindow::new(app);
        window.set_title("Miniserial");
        window.set_icon_name(Some(crate::APP_ID));
        window.set_default_size(1280, 820);
        window.set_size_request(800, 610);
        window.style_context().add_class("miniserial");
        let provider = gtk::CssProvider::new();
        if provider.load_from_data(include_bytes!("ui.css")).is_ok() {
            if let Some(screen) = gdk::Screen::default() {
                gtk::StyleContext::add_provider_for_screen(
                    &screen,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
        }
        let theme = gtk::Settings::default().expect("GTK 已初始化");
        theme.set_gtk_application_prefer_dark_theme(true);

        let root = column(0);
        window.add(&root);
        let header = styled(row(8), "top");
        let logo = styled(left("mini"), "brand");
        logo.set_markup("mini<span foreground=\"#77dbad\">serial</span>");
        header.pack_start(&logo, true, true, 0);
        let preferences = button("偏好设置");
        let quit = button("退出");
        header.add(&preferences);
        header.add(&quit);
        root.pack_start(&header, false, false, 0);
        let workspace = styled(column(12), "workspace");
        root.pack_start(&workspace, true, true, 0);

        let fields = Fields::new(&config.serial);
        workspace.pack_start(&fields.panel(), false, false, 0);
        let area = row(12);
        workspace.pack_start(&area, true, true, 0);

        let panel = styled(column(0), "panel");
        area.pack_start(&panel, true, true, 0);
        let toolbar = styled(row(6), "panel-head");
        toolbar.pack_start(&left("串口终端"), true, true, 0);
        let find = button("查找");
        let pause_button = button("暂停");
        let copy = button("复制");
        let export = button("导出");
        let clear = button("清空");
        for action in [&find, &pause_button, &copy, &export, &clear] {
            toolbar.add(action);
        }
        panel.pack_start(&toolbar, false, false, 0);
        let options = styled(row(7), "panel-head");
        let terminal_tab = gtk::RadioButton::with_label("终端");
        let text_tab = gtk::RadioButton::with_label_from_widget(&terminal_tab, "文本");
        let hex_tab = gtk::RadioButton::with_label_from_widget(&terminal_tab, "HEX");
        for tab in [&terminal_tab, &text_tab, &hex_tab] {
            options.add(tab);
        }
        let times = checked("时间戳", true);
        let directions = checked("收发标记", true);
        times.set_tooltip_text(Some("在文本与 HEX 视图显示时间戳"));
        directions.set_tooltip_text(Some("在文本与 HEX 视图显示收发方向"));
        let wrap = checked("换行", true);
        let scroll = checked("自动滚动", true);
        for option in [&times, &directions, &wrap, &scroll] {
            options.add(option);
        }
        panel.pack_start(&options, false, false, 0);
        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("查找终端内容，按 Enter 跳转"));
        search.set_no_show_all(true);
        panel.pack_start(&search, false, false, 0);

        let terminal = Terminal::new();
        terminal.font(config.font_size);
        terminal.scroll_on_output(true);
        let stack = gtk::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.add_named(&scrolled(&terminal.0, PolicyType::Never), "terminal");
        let output = text_view(false);
        output.set_wrap_mode(gtk::WrapMode::Char);
        stack.add_named(&scrolled(&output, PolicyType::Automatic), "log");
        stack.set_visible_child_name("terminal");
        panel.pack_start(&stack, true, true, 0);

        let footer = styled(row(8), "status");
        let traffic = styled(left("RX 0 B    TX 0 B"), "mono");
        let record_button = button("日志未记录");
        footer.pack_start(&traffic, true, true, 0);
        footer.add(&record_button);
        panel.pack_start(&footer, false, false, 0);

        let composer_panel = styled(column(7), "composer");
        let composer_head = row(6);
        composer_head.pack_start(&left("发送数据"), true, true, 0);
        let history_button = button("历史");
        let file_button = button("发送文件");
        let save_command = button("保存为命令");
        for action in [&history_button, &file_button, &save_command] {
            composer_head.add(action);
        }
        composer_panel.add(&composer_head);
        let composer = text_view(true);
        let composer_scroll = scrolled(&composer, PolicyType::Never);
        composer_scroll.set_min_content_height(68);
        composer.set_wrap_mode(gtk::WrapMode::Char);
        composer_panel.pack_start(&composer_scroll, false, false, 0);
        let send_bar = row(8);
        let format = combo(FORMATS, "text");
        let ending = combo(ENDINGS, "lf");
        let repeat_button = checked("定时发送", false);
        let interval = gtk::SpinButton::with_range(100.0, 3_600_000.0, 100.0);
        interval.set_value(1000.0);
        interval.set_width_chars(6);
        interval.set_sensitive(false);
        let send = styled(button("发送  Ctrl+Enter"), "primary");
        send_bar.add(&format);
        send_bar.add(&left("行尾"));
        send_bar.add(&ending);
        send_bar.add(&repeat_button);
        send_bar.add(&interval);
        send_bar.add(&left("ms"));
        send_bar.pack_end(&send, false, false, 0);
        composer_panel.add(&send_bar);
        panel.pack_start(&composer_panel, false, false, 0);

        let command_panel = styled(column(0), "panel");
        command_panel.set_size_request(245, -1);
        area.pack_start(&command_panel, false, false, 0);
        let command_head = styled(row(6), "panel-head");
        command_head.pack_start(&left("快捷命令"), true, true, 0);
        let add_command = styled(button("＋"), "primary");
        add_command.set_tooltip_text(Some("新建快捷命令"));
        command_head.add(&add_command);
        command_panel.pack_start(&command_head, false, false, 0);
        let command_content = styled(column(8), "command-content");
        let command_filter = gtk::SearchEntry::new();
        command_filter.set_placeholder_text(Some("搜索快捷命令"));
        command_content.pack_start(&command_filter, false, false, 0);
        let command_list = column(12);
        command_content.pack_start(&scrolled(&command_list, PolicyType::Never), true, true, 0);
        let transfer = row(6);
        let import = button("导入");
        let export_commands = button("导出");
        transfer.add(&import);
        transfer.add(&export_commands);
        command_content.pack_start(&transfer, false, false, 0);
        command_panel.pack_start(&command_content, true, true, 0);

        let bottom = styled(row(10), "status");
        let status_bar = styled(left("未连接"), "mono");
        let notice = left("");
        notice.set_ellipsize(gtk::pango::EllipsizeMode::End);
        bottom.pack_start(&notice, true, true, 0);
        bottom.pack_end(&status_bar, false, false, 0);
        workspace.pack_start(&bottom, false, false, 0);

        let ui = Rc::new(Self {
            app: app.clone(),
            window,
            display: RefCell::new(Display::new(&config.encoding)),
            settings: RefCell::new(config),
            fields,
            recording,
            writer: RefCell::new(Some(writer)),
            session: RefCell::new(session),
            serial_status: RefCell::new(serial::Status::default()),
            terminal,
            output,
            search,
            times,
            directions,
            wrap,
            scroll,
            pause_button,
            paused: Cell::new(false),
            view: Cell::new(View::Terminal),
            stack,
            record_button,
            notice,
            traffic,
            status_bar,
            composer,
            format,
            ending,
            interval,
            repeat_button,
            repeat: RefCell::new(None),
            commands: RefCell::new(
                settings::load("commands.json").unwrap_or_else(settings::default_commands),
            ),
            command_filter,
            command_list,
            history: RefCell::new(settings::load("history.json").unwrap_or_default()),
            next_id: Cell::new(2),
            composer_pending: RefCell::new(None),
            file_pending: Cell::new(None),
            file_button,
            updating: Cell::new(false),
        });

        on!(&ui, ui.fields.refresh, connect_clicked, |ui, _| ui
            .fields
            .refresh());
        on!(&ui, ui.fields.connect, connect_clicked, |ui, _| ui
            .toggle_connection());
        on!(&ui, preferences, connect_clicked, |ui, _| ui.preferences());
        on!(&ui, quit, connect_clicked, |ui, _| ui.app.quit());
        on!(&ui, ui.record_button, connect_clicked, |ui, _| ui
            .log_dialog());
        on!(&ui, find, connect_clicked, |ui, _| {
            if gtk::prelude::WidgetExt::is_visible(&ui.search) {
                ui.search.hide();
            } else {
                ui.search.show();
                ui.search.grab_focus();
            }
        });
        on!(&ui, ui.search, connect_activate, |ui, _| ui.find());
        on!(&ui, ui.pause_button, connect_clicked, |ui, _| ui.pause());
        on!(&ui, copy, connect_clicked, |ui, _| ui.copy());
        on!(&ui, export, connect_clicked, |ui, _| ui.export_output());
        on!(&ui, clear, connect_clicked, |ui, _| ui.clear());
        for (tab, view) in [
            (terminal_tab, View::Terminal),
            (text_tab, View::Text),
            (hex_tab, View::Hex),
        ] {
            on!(&ui, tab, connect_toggled, |ui, tab| if tab.is_active() {
                ui.change_view(view);
            });
        }
        for control in [&ui.times, &ui.directions] {
            on!(&ui, control, connect_toggled, |ui, _| ui.rebuild_log());
        }
        on!(&ui, ui.wrap, connect_toggled, |ui, control| {
            ui.output.set_wrap_mode(if control.is_active() {
                gtk::WrapMode::Char
            } else {
                gtk::WrapMode::None
            });
            ui.set_terminal_wrap();
        });
        on!(&ui, ui.scroll, connect_toggled, |ui, control| {
            ui.terminal.scroll_on_output(control.is_active());
            if control.is_active() {
                ui.scroll_log();
            }
        });
        on!(&ui, ui.repeat_button, connect_toggled, |ui, button| {
            ui.interval.set_sensitive(button.is_active());
            if !button.is_active() {
                ui.repeat.borrow_mut().take();
            }
        });
        on!(&ui, send, connect_clicked, |ui, _| ui.send_composer(false));
        on!(&ui, history_button, connect_clicked, |ui, _| ui
            .show_history());
        on!(&ui, ui.file_button, connect_clicked, |ui, _| ui
            .choose_send_file());
        on!(&ui, ui.command_filter, connect_search_changed, |ui, _| ui
            .render_commands());
        on!(&ui, add_command, connect_clicked, |ui, _| ui
            .edit_command(None, None));
        on!(&ui, save_command, connect_clicked, |ui, _| ui
            .edit_command(None, Some(ui.payload())));
        on!(&ui, import, connect_clicked, |ui, _| ui.import_commands());
        on!(&ui, export_commands, connect_clicked, |ui, _| ui
            .export_commands());
        let weak = Rc::downgrade(&ui);
        ui.window.connect_delete_event(move |window, _| {
            if let Some(ui) = weak.upgrade() {
                let status = ui.serial_status.borrow();
                if status.connected || status.reconnecting || ui.recording.status().draining {
                    window.hide();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&ui);
        ui.composer.connect_key_press_event(move |_, event| {
            if event.state().contains(gdk::ModifierType::CONTROL_MASK)
                && matches!(
                    event.keyval(),
                    gdk::keys::constants::Return | gdk::keys::constants::KP_Enter
                )
            {
                if let Some(ui) = weak.upgrade() {
                    ui.send_composer(true);
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.terminal.connect_commit(move |bytes| {
            if let Some(ui) = weak.upgrade() {
                if ui.serial_status.borrow().connected {
                    let encoding = ui.settings.borrow().encoding.clone();
                    let encoded = if encoding == "GBK" {
                        std::str::from_utf8(bytes).map_or_else(
                            |_| Ok(bytes.to_vec()),
                            |text| settings::encode(text, &encoding),
                        )
                    } else if encoding == "ASCII" && !bytes.is_ascii() {
                        Err("内容包含非 ASCII 字符".into())
                    } else {
                        Ok(bytes.to_vec())
                    };
                    match encoded {
                        Ok(bytes) => {
                            ui.post(Request::Send(0, bytes));
                        }
                        Err(error) => ui.message(&error),
                    }
                }
            }
        });
        ui.fields.refresh();
        ui.render_commands();
        ui.times.set_sensitive(false);
        ui.directions.set_sensitive(false);
        ui.window.show_all();
        ui.stack.set_visible_child_name("terminal");
        ui.terminal.0.grab_focus();
        if auto_connect {
            ui.toggle_connection();
        }
        Self::schedule(&ui);
        Ok(ui)
    }

    pub fn present(&self) {
        self.window.present();
        self.rebuild_log();
    }

    pub fn shutdown(&self) {
        self.session.borrow_mut().shutdown();
        self.recording.shutdown();
        if let Some(writer) = self.writer.borrow_mut().take() {
            let _ = writer.join();
        }
    }

    fn schedule(ui: &Rc<Self>) {
        let weak = Rc::downgrade(ui);
        let active = ui.updating.get()
            || ui.serial_status.borrow().connected
            || ui.serial_status.borrow().reconnecting;
        glib::timeout_add_local_once(
            Duration::from_millis(if active { 16 } else { 150 }),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.tick();
                    Self::schedule(&ui);
                }
            },
        );
    }

    fn tick(&self) {
        let update = self.session.borrow().update();
        let finished_connect = !update.events.is_empty() && self.updating.replace(false);
        let status = update.status;
        let status_changed = {
            let previous = self.serial_status.borrow();
            (
                previous.connected,
                previous.reconnecting,
                previous.message.as_str(),
            ) != (
                status.connected,
                status.reconnecting,
                status.message.as_str(),
            )
        };
        if finished_connect || status_changed {
            self.fields.connect.set_sensitive(true);
            if !status.connected {
                self.stop_repeat();
            }
            self.fields.set_live(status.connected, status.reconnecting);
            self.message(&status.message);
            if status.connected {
                self.terminal.0.grab_focus();
            }
        }
        *self.serial_status.borrow_mut() = status.clone();
        if update.skipped {
            self.display.borrow_mut().reset_streams();
            self.terminal.reset();
            self.set_terminal_wrap();
            self.message("界面已跳过积压输出，磁盘录制按原始串口字节进行");
        }

        if !update.events.is_empty() {
            let mut terminal = Vec::new();
            let mut text = String::new();
            let view = self.view.get();
            let show_log = view != View::Terminal && !self.paused.get() && self.window.is_visible();
            let echo = self.settings.borrow().echo;
            let mut display = self.display.borrow_mut();
            for event in update.events {
                let output = show_log.then_some((
                    &mut text,
                    view,
                    self.times.is_active(),
                    self.directions.is_active(),
                ));
                display.add(event, &mut terminal, echo, output);
            }
            drop(display);
            self.terminal.feed(&terminal);
            if !text.is_empty() {
                self.append_log(&text);
            }
        }

        for completion in update.completed {
            self.complete(completion);
        }
        self.repeat_tick(status.connected);
        let log = self.recording.status();
        label(
            &self.traffic,
            &format!("RX {}    TX {}", size(status.rx), size(status.tx)),
        );
        let elapsed = status.since.map_or(0, |time| time.elapsed().as_secs());
        let config = self.settings.borrow();
        label(
            &self.status_bar,
            &format!(
                "{}  ·  {} baud  ·  {}  ·  {:02}:{:02}:{:02}",
                self.fields.status.text(),
                config.serial.baud,
                config.encoding,
                elapsed / 3600,
                (elapsed / 60) % 60,
                elapsed % 60
            ),
        );
        let recording = if !log.error.is_empty() {
            "日志写入异常"
        } else if log.draining {
            "日志收尾中"
        } else if log.active {
            "● 日志记录中"
        } else {
            "日志未记录"
        };
        if self.record_button.label().as_deref() != Some(recording) {
            self.record_button.set_label(recording);
        }
    }

    fn message(&self, message: &str) {
        label(&self.notice, message);
    }

    fn post(&self, request: Request) -> bool {
        match self.session.borrow().post(request) {
            Ok(()) => true,
            Err(error) => {
                self.message(&error);
                false
            }
        }
    }

    fn toggle_connection(&self) {
        let status = self.serial_status.borrow();
        if status.connected || status.reconnecting {
            self.post(Request::Disconnect);
            return;
        }
        drop(status);
        let mut settings = self.settings.borrow_mut();
        let Some(config) = self.fields.config(&settings.serial) else {
            self.message("请填写设备路径和有效波特率");
            return;
        };
        settings.serial = config.clone();
        self.persist("settings.json", &*settings);
        if self.post(Request::Connect(config, settings.logging.clone())) {
            self.updating.set(true);
            self.fields.connect.set_sensitive(false);
            self.message("正在连接串口");
        }
    }

    fn change_view(&self, view: View) {
        self.view.set(view);
        self.times.set_sensitive(view != View::Terminal);
        self.directions.set_sensitive(view != View::Terminal);
        if !self.paused.get() {
            self.stack
                .set_visible_child_name(if view == View::Terminal {
                    "terminal"
                } else {
                    "log"
                });
            if view == View::Terminal {
                self.terminal.0.grab_focus();
            } else {
                self.rebuild_log();
            }
        }
    }

    fn set_terminal_wrap(&self) {
        self.terminal.feed(if self.wrap.is_active() {
            b"\x1b[?7h"
        } else {
            b"\x1b[?7l"
        });
    }

    fn pause(&self) {
        let paused = !self.paused.get();
        self.paused.set(paused);
        self.pause_button
            .set_label(if paused { "恢复" } else { "暂停" });
        if paused {
            if self.view.get() == View::Terminal {
                let text = self
                    .terminal
                    .contents()
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default();
                buffer(&self.output).set_text(&text);
                self.stack.set_visible_child_name("log");
                self.scroll_log();
            }
            self.message("显示已暂停");
        } else {
            self.change_view(self.view.get());
            self.message("已恢复显示");
        }
    }

    fn rebuild_log(&self) {
        if self.paused.get() || self.view.get() == View::Terminal {
            return;
        }
        let text = self.display.borrow().render(
            self.view.get(),
            self.times.is_active(),
            self.directions.is_active(),
            false,
        );
        buffer(&self.output).set_text(&text);
        self.scroll_log();
    }

    fn append_log(&self, text: &str) {
        let buffer = buffer(&self.output);
        buffer.insert(&mut buffer.end_iter(), text);
        let excess = buffer.char_count() - TEXT_LIMIT;
        if excess > 0 {
            let mut end = buffer.iter_at_offset(excess);
            end.forward_line();
            buffer.delete(&mut buffer.start_iter(), &mut end);
        }
        self.scroll_log();
    }

    fn scroll_log(&self) {
        if self.scroll.is_active() {
            self.output
                .scroll_to_iter(&mut buffer(&self.output).end_iter(), 0.0, false, 0.0, 0.0);
        }
    }

    fn clear(&self) {
        self.display.borrow_mut().clear();
        self.terminal.reset();
        self.set_terminal_wrap();
        buffer(&self.output).set_text("");
        self.message("已清空界面");
    }

    fn find(&self) {
        let text = self.search.text();
        if text.is_empty() {
            return;
        }
        let found = if self.view.get() == View::Terminal && !self.paused.get() {
            match self.terminal.find(&text) {
                Ok(found) => found,
                Err(error) => {
                    self.message(&error);
                    return;
                }
            }
        } else {
            let buffer = buffer(&self.output);
            let start = buffer
                .selection_bounds()
                .map_or_else(|| buffer.start_iter(), |(_, end)| end);
            let flags = gtk::TextSearchFlags::CASE_INSENSITIVE;
            let found = start
                .forward_search(&text, flags, None)
                .or_else(|| buffer.start_iter().forward_search(&text, flags, None));
            if let Some((mut start, end)) = found {
                buffer.select_range(&start, &end);
                self.output
                    .scroll_to_iter(&mut start, 0.05, false, 0.0, 0.0);
                true
            } else {
                false
            }
        };
        self.message(if found {
            "已定位匹配内容"
        } else {
            "没有匹配内容"
        });
    }

    fn visible_text(&self) -> String {
        if self.paused.get() {
            return text(&self.output);
        }
        let view = self.view.get();
        if view == View::Terminal {
            return self
                .terminal
                .contents()
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
        }
        self.display.borrow().render(
            view,
            self.times.is_active(),
            self.directions.is_active(),
            true,
        )
    }

    fn copy(&self) {
        let buffer = buffer(&self.output);
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        if self.view.get() != View::Terminal || self.paused.get() {
            if let Some((start, end)) = buffer.selection_bounds() {
                let text = buffer.text(&start, &end, true).unwrap_or_default();
                clipboard.set_text(&text);
                return;
            }
        } else if self.terminal.has_selection() {
            self.terminal.copy();
            return;
        }
        clipboard.set_text(&self.visible_text());
        self.message("内容已复制");
    }

    fn export_output(&self) {
        if let Some(path) = self.choose_file(
            "导出近期输出",
            gtk::FileChooserAction::Save,
            "miniserial-output.txt",
        ) {
            match fs::write(path, self.visible_text()) {
                Ok(()) => self.message("输出已导出"),
                Err(error) => self.message(&format!("导出失败：{error}")),
            }
        }
    }

    fn payload(&self) -> Payload {
        Payload {
            body: text(&self.composer),
            format: active(&self.format, "text"),
            ending: active(&self.ending, "lf"),
        }
    }

    fn id(&self) -> u64 {
        let current = self.next_id.get();
        self.next_id.set(current + 1);
        current
    }

    fn send_composer(&self, clear: bool) {
        if self.composer_pending.borrow().is_some() {
            return;
        }
        if self.file_pending.get().is_some() {
            self.message("文件正在发送");
            return;
        }
        let payload = self.payload();
        let bytes = match payload.bytes(&self.settings.borrow().encoding) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.message(&error);
                return;
            }
        };
        let id = self.id();
        if self.post(Request::Send(id, bytes.clone())) {
            *self.composer_pending.borrow_mut() = Some((id, InFlight { payload, clear }));
            let interval = Duration::from_millis(self.interval.value_as_int() as u64);
            *self.repeat.borrow_mut() = self.repeat_button.is_active().then(|| Repeat {
                bytes,
                interval,
                next: Instant::now() + interval,
                waiting: false,
            });
        }
    }

    fn repeat_tick(&self, connected: bool) {
        if !connected {
            return;
        }
        let mut repeat = self.repeat.borrow_mut();
        if let Some(repeat) = repeat.as_mut() {
            if !repeat.waiting
                && Instant::now() >= repeat.next
                && self.composer_pending.borrow().is_none()
            {
                repeat.waiting = self.post(Request::Send(1, repeat.bytes.clone()));
                repeat.next = Instant::now() + repeat.interval;
            }
        }
    }

    fn stop_repeat(&self) {
        self.repeat.borrow_mut().take();
        self.repeat_button.set_active(false);
    }

    fn complete(&self, completion: serial::Completion) {
        let id = completion.id;
        if id == 1 {
            if let Some(repeat) = self.repeat.borrow_mut().as_mut() {
                repeat.waiting = false;
            }
        }
        let mut pending = self.composer_pending.borrow_mut();
        let composer = if pending.as_ref().is_some_and(|(key, _)| *key == id) {
            pending.take()
        } else {
            None
        };
        drop(pending);
        let file = self.file_pending.get() == Some(id);
        if file {
            self.file_pending.set(None);
            self.file_button.set_label("发送文件");
            self.file_button.set_sensitive(true);
        }
        match completion.result {
            Ok(count) if id > 1 => {
                if let Some((_, InFlight { payload, clear })) = composer {
                    if clear && text(&self.composer) == payload.body {
                        buffer(&self.composer).set_text("");
                    }
                    let mut history = self.history.borrow_mut();
                    history.insert(0, payload);
                    history.truncate(50);
                    while history.iter().map(|item| item.body.len()).sum::<usize>() > 512 * 1024 {
                        history.pop();
                    }
                    self.persist("history.json", &*history);
                }
                self.message(&format!(
                    "{}已发送 {} 字节",
                    if file { "文件 " } else { "" },
                    count
                ));
            }
            Err(error) => {
                if id == 1 || composer.is_some() {
                    self.stop_repeat();
                }
                self.message(&error);
            }
            Ok(_) => {}
        }
    }

    fn choose_send_file(&self) {
        if !self.serial_status.borrow().connected {
            self.message("请先连接串口");
            return;
        }
        if let Some(path) = self.choose_file("发送原始文件", gtk::FileChooserAction::Open, "")
        {
            self.stop_repeat();
            let id = self.id();
            if self.post(Request::SendFile(id, path)) {
                self.file_pending.set(Some(id));
                self.file_button.set_label("发送中…");
                self.file_button.set_sensitive(false);
            }
        }
    }

    fn persist(&self, name: &str, data: &impl serde::Serialize) {
        if let Err(error) = settings::save(name, data) {
            self.message(&format!("保存失败：{error}"));
        }
    }

    fn choose_file(
        &self,
        title: &str,
        action: gtk::FileChooserAction,
        name: &str,
    ) -> Option<PathBuf> {
        let dialog = gtk::FileChooserNative::new(
            Some(title),
            Some(&self.window),
            action,
            Some(if action == gtk::FileChooserAction::Save {
                "保存"
            } else {
                "打开"
            }),
            Some("取消"),
        );
        if action == gtk::FileChooserAction::Save {
            dialog.set_current_name(name);
        }
        let path = (dialog.run() == ResponseType::Accept)
            .then(|| dialog.filename())
            .flatten();
        dialog.hide();
        path
    }

    fn dialog(&self, title: &str, actions: &[(&str, ResponseType)]) -> gtk::Dialog {
        let dialog = gtk::Dialog::with_buttons(
            Some(title),
            Some(&self.window),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            actions,
        );
        dialog.set_default_width(460);
        dialog.content_area().set_border_width(12);
        dialog.content_area().set_spacing(8);
        dialog
    }

    fn log_dialog(&self) {
        let status = self.recording.status();
        let config = self.settings.borrow().logging.clone();
        let dialog = self.dialog(
            "持续日志记录",
            &[
                ("关闭", ResponseType::Close),
                (
                    if status.active {
                        "停止记录"
                    } else {
                        "开始记录"
                    },
                    ResponseType::Accept,
                ),
            ],
        );
        let directory = Entry::new();
        directory.set_text(&config.directory.to_string_lossy());
        let limit = gtk::SpinButton::with_range(1.0, 300.0, 1.0);
        limit.set_value(config.size_mb as f64);
        directory.set_sensitive(!status.active);
        limit.set_sensitive(!status.active);
        let content = dialog.content_area();
        content.add(&field("目录", &directory));
        content.add(&field("单文件大小（MiB）", &limit));
        if !status.file.as_os_str().is_empty() {
            let file = left(&status.file.to_string_lossy());
            file.set_selectable(true);
            file.set_line_wrap(true);
            content.add(&file);
        }
        let summary = left(&format!(
            "已写入 {}    保留 {} / {}",
            size(status.written),
            size(status.retained),
            size(RETENTION_LIMIT)
        ));
        content.add(&summary);
        if !status.error.is_empty() {
            let problem = left(&status.error);
            problem.set_line_wrap(true);
            content.add(&problem);
        }
        dialog.show_all();
        let response = dialog.run();
        unsafe { dialog.destroy() };
        if response == ResponseType::Accept {
            if status.active {
                self.recording.stop();
            } else {
                let mut settings = self.settings.borrow_mut();
                let configuration = settings::LogConfig {
                    directory: directory.text().trim().into(),
                    size_mb: limit.value_as_int() as u32,
                };
                match self.recording.start(configuration.clone()) {
                    Ok(()) => {
                        settings.logging = configuration;
                        self.persist("settings.json", &*settings);
                    }
                    Err(error) => self.message(&error),
                }
            }
        }
    }

    fn preferences(&self) {
        let config = self.settings.borrow().clone();
        let dialog = self.dialog(
            "偏好设置",
            &[
                ("取消", ResponseType::Cancel),
                ("确定", ResponseType::Accept),
            ],
        );
        dialog
            .add_button("发送 BREAK", ResponseType::Other(1))
            .set_sensitive(self.serial_status.borrow().connected);
        let font_size = gtk::SpinButton::with_range(9.0, 32.0, 1.0);
        font_size.set_value(config.font_size as f64);
        let encoding = combo(
            &[("UTF-8", "UTF-8"), ("ASCII", "ASCII"), ("GBK", "GBK")],
            &config.encoding,
        );
        let echo = checked("本地回显", config.echo);
        let dtr = checked("DTR", config.serial.dtr);
        let rts = checked("RTS", config.serial.rts);
        rts.set_sensitive(
            !self.serial_status.borrow().connected || config.serial.flow != "RTS/CTS",
        );
        let reconnect = checked("设备断开后自动重连", config.serial.reconnect);
        let content = dialog.content_area();
        content.add(&field("终端字号（px）", &font_size));
        content.add(&field("编码", &encoding));
        for check in [&echo, &dtr, &rts, &reconnect] {
            content.add(check);
        }
        dialog.show_all();
        let response = dialog.run();
        unsafe { dialog.destroy() };
        if response == ResponseType::Other(1) {
            self.post(Request::Break);
            return;
        }
        if response != ResponseType::Accept {
            return;
        }
        let mut settings = self.settings.borrow_mut();
        let encoding = active(&encoding, "UTF-8");
        if encoding != settings.encoding {
            self.display.borrow_mut().change_encoding(&encoding);
            self.terminal.reset();
            self.set_terminal_wrap();
            settings.encoding = encoding;
        }
        settings.font_size = font_size.value_as_int() as u32;
        settings.echo = echo.is_active();
        settings.serial.dtr = dtr.is_active();
        settings.serial.rts = rts.is_active();
        settings.serial.reconnect = reconnect.is_active();
        self.terminal.font(settings.font_size);
        self.persist("settings.json", &*settings);
        if self.serial_status.borrow().connected || self.serial_status.borrow().reconnecting {
            self.post(Request::Controls {
                dtr: (settings.serial.dtr != config.serial.dtr).then_some(settings.serial.dtr),
                rts: (settings.serial.rts != config.serial.rts).then_some(settings.serial.rts),
                reconnect: settings.serial.reconnect,
            });
        }
        self.rebuild_log();
    }

    fn render_commands(self: &Rc<Self>) {
        for child in self.command_list.children() {
            self.command_list.remove(&child);
        }
        let query = self.command_filter.text().to_lowercase();
        let commands = self.commands.borrow();
        let mut groups = BTreeMap::<&str, Vec<&Command>>::new();
        for command in commands.iter().filter(|command| {
            query.is_empty()
                || format!(
                    "{} {} {}",
                    command.name, command.group, command.payload.body
                )
                .to_lowercase()
                .contains(&query)
        }) {
            groups.entry(&command.group).or_default().push(command);
        }
        for (group, commands) in &groups {
            let section = column(6);
            section.pack_start(&styled(wrapped_label(group), "caption"), false, false, 0);
            for command in commands {
                let card = styled(column(4), "command-card");
                card.set_margin_start(6);
                card.pack_start(&wrapped_label(&command.name), false, false, 0);

                let details = row(4);
                let preview = styled(
                    left(command.payload.body.lines().next().unwrap_or_default()),
                    "mono",
                );
                preview.style_context().add_class("caption");
                preview.set_ellipsize(gtk::pango::EllipsizeMode::End);
                preview.set_max_width_chars(20);
                details.pack_start(&preview, true, true, 0);
                let edit = button("编辑");
                let send = button("▶");
                send.set_tooltip_text(Some("发送快捷命令"));
                details.add(&edit);
                details.add(&send);
                card.pack_start(&details, false, false, 0);
                let command = (*command).clone();
                let payload = command.payload.clone();
                on!(self, edit, connect_clicked, |ui, _| ui
                    .edit_command(Some(command.clone()), None));
                on!(self, send, connect_clicked, |ui, _| ui
                    .send_payload(&payload));
                section.pack_start(&card, false, false, 0);
            }
            self.command_list.pack_start(&section, false, false, 0);
        }
        if groups.is_empty() {
            self.command_list.add(&left("没有匹配的命令"));
        }
        self.command_list.show_all();
    }

    fn send_payload(&self, payload: &Payload) {
        if self.file_pending.get().is_some() {
            self.message("文件正在发送");
            return;
        }
        match payload.bytes(&self.settings.borrow().encoding) {
            Ok(bytes) => {
                self.post(Request::Send(self.id(), bytes));
            }
            Err(error) => self.message(&error),
        }
    }

    fn edit_command(self: &Rc<Self>, original: Option<Command>, initial: Option<Payload>) {
        let dialog = self.dialog(
            if original.is_some() {
                "编辑快捷命令"
            } else {
                "新建快捷命令"
            },
            &[
                ("取消", ResponseType::Cancel),
                ("保存", ResponseType::Accept),
            ],
        );
        if original.is_some() {
            dialog.add_button("删除", ResponseType::Other(1));
        }
        let name = Entry::new();
        name.set_max_length(80);
        let group = Entry::new();
        let body = text_view(true);
        let initial = original
            .as_ref()
            .map(|item| item.payload.clone())
            .or(initial)
            .unwrap_or_else(|| self.payload());
        name.set_text(original.as_ref().map_or("", |item| &item.name));
        group.set_text(original.as_ref().map_or("自定义命令", |item| &item.group));
        buffer(&body).set_text(&initial.body);
        let format = combo(FORMATS, &initial.format);
        let ending = combo(ENDINGS, &initial.ending);
        let content = dialog.content_area();
        content.add(&field("命令名称", &name));
        content.add(&field("分组", &group));
        let body_scroll = scrolled(&body, PolicyType::Never);
        body_scroll.set_min_content_height(100);
        content.add(&field("命令内容", &body_scroll));
        let options = row(8);
        options.add(&field("格式", &format));
        options.add(&field("行尾", &ending));
        content.add(&options);
        let error = left("");
        content.add(&error);
        dialog.show_all();
        loop {
            match dialog.run() {
                ResponseType::Accept => {
                    let name = name.text().trim().to_owned();
                    let group = group.text().trim().to_owned();
                    let payload = Payload {
                        body: text(&body),
                        format: active(&format, "text"),
                        ending: active(&ending, "lf"),
                    };
                    if name.is_empty() || group.is_empty() || payload.body.is_empty() {
                        label(&error, "请填写命令名称、分组和内容");
                        continue;
                    }
                    if let Err(problem) = payload.bytes("UTF-8") {
                        label(&error, &problem);
                        continue;
                    }
                    let id = original.as_ref().map_or_else(
                        || glib::uuid_string_random().to_string(),
                        |item| item.id.clone(),
                    );
                    let mut commands = self.commands.borrow_mut();
                    if let Some(item) = commands.iter_mut().find(|item| item.id == id) {
                        *item = Command {
                            id,
                            name,
                            group,
                            payload,
                        };
                    } else {
                        commands.push(Command {
                            id,
                            name,
                            group,
                            payload,
                        });
                    }
                    self.persist("commands.json", &*commands);
                    break;
                }
                ResponseType::Other(1) => {
                    if let Some(original) = &original {
                        let mut commands = self.commands.borrow_mut();
                        commands.retain(|item| item.id != original.id);
                        self.persist("commands.json", &*commands);
                    }
                    break;
                }
                _ => break,
            }
        }
        unsafe { dialog.destroy() };
        self.render_commands();
    }

    fn import_commands(self: &Rc<Self>) {
        let Some(path) = self.choose_file("导入快捷命令 JSON", gtk::FileChooserAction::Open, "")
        else {
            return;
        };
        let result = (|| -> Result<Vec<Command>, String> {
            let mut data = Vec::new();
            fs::File::open(path)
                .and_then(|file| file.take(2 * 1024 * 1024 + 1).read_to_end(&mut data))
                .map_err(|error| error.to_string())?;
            if data.len() > 2 * 1024 * 1024 {
                return Err("命令库超过 2 MiB".into());
            }
            let mut commands: Vec<Command> =
                serde_json::from_slice(&data).map_err(|error| error.to_string())?;
            if commands.len() > 1000 {
                return Err("一次最多导入 1000 个命令".into());
            }
            for command in &mut commands {
                if command.name.trim().is_empty()
                    || (command.name.contains('\0') || command.group.contains('\0'))
                    || command.payload.body.is_empty()
                {
                    return Err("命令名称或内容无效".into());
                }
                command.payload.bytes("UTF-8")?;
                command.id = glib::uuid_string_random().to_string();
            }
            Ok(commands)
        })();
        match result {
            Ok(commands) => {
                let count = commands.len();
                self.commands.borrow_mut().extend(commands);
                self.persist("commands.json", &*self.commands.borrow());
                self.render_commands();
                self.message(&format!("已导入 {count} 条命令"));
            }
            Err(error) => self.message(&format!("导入失败：{error}")),
        }
    }

    fn export_commands(&self) {
        if let Some(path) = self.choose_file(
            "导出快捷命令 JSON",
            gtk::FileChooserAction::Save,
            "miniserial-commands.json",
        ) {
            match settings::write_json(&path, &*self.commands.borrow()) {
                Ok(()) => self.message("命令库已导出"),
                Err(error) => self.message(&format!("导出失败：{error}")),
            }
        }
    }

    fn show_history(&self) {
        let dialog = self.dialog("发送历史", &[("关闭", ResponseType::Close)]);
        let items = column(6);
        for (index, item) in self.history.borrow().iter().enumerate() {
            let button = button(&item.body.chars().take(100).collect::<String>());
            let dialog = dialog.clone();
            button.connect_clicked(move |_| dialog.response(ResponseType::Other(index as u16)));
            items.pack_start(&button, false, false, 0);
        }
        if self.history.borrow().is_empty() {
            items.add(&left("暂无发送历史"));
        }
        let scroll = scrolled(&items, PolicyType::Never);
        scroll.set_min_content_height(240);
        dialog.content_area().pack_start(&scroll, true, true, 0);
        dialog.show_all();
        let response = dialog.run();
        unsafe { dialog.destroy() };
        if let ResponseType::Other(index) = response {
            if let Some(item) = self.history.borrow().get(index as usize) {
                buffer(&self.composer).set_text(&item.body);
                self.format.set_active_id(Some(&item.format));
                self.ending.set_active_id(Some(&item.ending));
                self.composer.grab_focus();
            }
        }
    }
}

impl Fields {
    fn new(config: &SerialConfig) -> Self {
        let port = ComboBoxText::with_entry();
        let baud = ComboBoxText::with_entry();
        for rate in BAUDS {
            baud.append_text(rate);
        }
        let port_input = input(&port);
        port_input.set_text(&config.port);
        port_input.set_width_chars(16);
        port_input.set_placeholder_text(Some("/dev/ttyUSB0"));
        let baud_input = input(&baud);
        baud_input.set_text(&config.baud.to_string());
        baud_input.set_width_chars(8);
        Self {
            port,
            baud,
            bits: combo(
                &[("5", "5"), ("6", "6"), ("7", "7"), ("8", "8")],
                &config.bits.to_string(),
            ),
            parity: combo(
                &[
                    ("N", "None"),
                    ("E", "Even"),
                    ("O", "Odd"),
                    ("M", "Mark"),
                    ("S", "Space"),
                ],
                &config.parity,
            ),
            stop: combo(&[("1", "1"), ("1.5", "1.5"), ("2", "2")], &config.stop),
            flow: combo(
                &[
                    ("None", "None"),
                    ("RTS/CTS", "RTS/CTS"),
                    ("XON/XOFF", "XON/XOFF"),
                ],
                &config.flow,
            ),
            connect: styled(button("连接串口"), "primary"),
            refresh: button("刷新"),
            status: left("未连接"),
        }
    }

    fn panel(&self) -> GtkBox {
        let panel = styled(styled(column(8), "panel"), "connection");
        let heading = row(10);
        heading.pack_start(&left("串口连接"), true, true, 0);
        heading.pack_end(&self.status, false, false, 0);
        panel.pack_start(&heading, false, false, 0);
        let fields = row(8);
        let device = row(4);
        device.pack_start(&self.port, true, true, 0);
        device.add(&self.refresh);
        fields.pack_start(&field("串口设备", &device), true, true, 0);
        for (label, combo) in [
            ("波特率", &self.baud),
            ("数据位", &self.bits),
            ("校验位", &self.parity),
            ("停止位", &self.stop),
            ("流控", &self.flow),
        ] {
            fields.pack_start(&field(label, combo), false, false, 0);
        }
        self.connect.set_valign(gtk::Align::End);
        fields.pack_end(&self.connect, false, false, 0);
        panel.pack_start(&fields, false, false, 0);
        panel
    }

    fn refresh(&self) {
        let entry = input(&self.port);
        let value = entry.text();
        self.port.remove_all();
        for port in serial::devices() {
            self.port.append_text(&port);
        }
        entry.set_text(&value);
    }

    fn config(&self, previous: &SerialConfig) -> Option<SerialConfig> {
        let port = input(&self.port).text().trim().to_owned();
        let baud = input(&self.baud)
            .text()
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|baud| *baud > 0)?;
        if port.is_empty() {
            return None;
        }
        Some(SerialConfig {
            port,
            baud,
            bits: active(&self.bits, "8").parse().ok()?,
            parity: active(&self.parity, "N"),
            stop: active(&self.stop, "1"),
            flow: active(&self.flow, "None"),
            ..previous.clone()
        })
    }

    fn set_live(&self, connected: bool, reconnecting: bool) {
        let live = connected || reconnecting;
        self.connect.set_label(if connected {
            "断开串口"
        } else if reconnecting {
            "取消重连"
        } else {
            "连接串口"
        });
        label(
            &self.status,
            if connected {
                "● 已连接"
            } else if reconnecting {
                "正在重连"
            } else {
                "未连接"
            },
        );
        for control in [
            &self.port,
            &self.baud,
            &self.bits,
            &self.parity,
            &self.stop,
            &self.flow,
        ] {
            control.set_sensitive(!live);
        }
        self.refresh.set_sensitive(!live);
    }
}

fn row(spacing: i32) -> GtkBox {
    GtkBox::new(Horizontal, spacing)
}
fn column(spacing: i32) -> GtkBox {
    GtkBox::new(Vertical, spacing)
}
fn button(text: &str) -> Button {
    Button::with_label(text)
}
fn left(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.0);
    label
}
fn wrapped_label(text: &str) -> Label {
    let label = left(text);
    label.set_line_wrap(true);
    label.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_max_width_chars(20);
    label
}
fn label(label: &Label, text: &str) {
    if label.text() != text {
        label.set_text(text);
    }
}
fn styled<T: IsA<gtk::Widget>>(widget: T, class: &str) -> T {
    widget.style_context().add_class(class);
    widget
}
fn field(label: &str, widget: &impl IsA<gtk::Widget>) -> GtkBox {
    let wrapper = column(4);
    wrapper.add(&styled(left(label), "caption"));
    wrapper.add(widget);
    wrapper
}
fn checked(label: &str, active: bool) -> CheckButton {
    let button = CheckButton::with_label(label);
    button.set_active(active);
    button
}
fn scrolled(widget: &impl IsA<gtk::Widget>, horizontal: PolicyType) -> ScrolledWindow {
    let scrolled = ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scrolled.set_policy(horizontal, PolicyType::Automatic);
    scrolled.add(widget);
    scrolled
}
fn combo(items: &[(&str, &str)], selected: &str) -> ComboBoxText {
    let combo = ComboBoxText::new();
    for (id, label) in items {
        combo.append(Some(id), label);
    }
    if !combo.set_active_id(Some(selected)) {
        combo.set_active(Some(0));
    }
    combo
}
fn active(combo: &ComboBoxText, fallback: &str) -> String {
    combo
        .active_id()
        .map_or_else(|| fallback.to_owned(), |id| id.to_string())
}
fn input(combo: &ComboBoxText) -> Entry {
    combo
        .child()
        .and_downcast()
        .expect("可编辑的组合框包含文本输入")
}
fn text_view(editable: bool) -> TextView {
    let view = TextView::new();
    view.set_editable(editable);
    view.set_cursor_visible(editable);
    view.set_monospace(true);
    view.set_left_margin(7);
    view.set_right_margin(7);
    view.set_top_margin(5);
    view
}
fn buffer(view: &TextView) -> TextBuffer {
    view.buffer().expect("文本控件包含缓冲区")
}
fn text(view: &TextView) -> String {
    let buffer = buffer(view);
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), true)
        .unwrap_or_default()
        .to_string()
}
fn size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
