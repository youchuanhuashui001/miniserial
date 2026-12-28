mod display;
mod recording;
mod serial;
mod settings;
mod terminal;
mod ui;

use glib::translate::from_glib;
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

const APP_ID: &str = "io.github.miniserial";

fn main() -> glib::ExitCode {
    let mut arguments = std::env::args().skip(1);
    let mut device = None;
    let mut baud = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => {
                println!("用法：miniserial [--device /dev/ttyUSB0] [--baud 115200]");
                return glib::ExitCode::SUCCESS;
            }
            "--device" => match arguments.next() {
                Some(value) if !value.is_empty() && !value.starts_with("--") => {
                    device = Some(value)
                }
                _ => {
                    eprintln!("--device 需要设备路径");
                    return glib::ExitCode::FAILURE;
                }
            },
            "--baud" => match arguments
                .next()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|value| *value > 0)
            {
                Some(value) => baud = Some(value),
                None => {
                    eprintln!("--baud 需要正整数");
                    return glib::ExitCode::FAILURE;
                }
            },
            _ => {
                eprintln!("未知参数 {argument}，请运行 miniserial --help");
                return glib::ExitCode::FAILURE;
            }
        }
    }

    let application = gtk::Application::new(Some(APP_ID), gio::ApplicationFlags::empty());
    let running = Rc::new(RefCell::new(None::<Rc<ui::Ui>>));
    let window = Rc::clone(&running);
    application.connect_activate(move |app| {
        if let Some(ui) = window.borrow().as_ref() {
            ui.present();
            return;
        }
        match ui::Ui::new(app, device.clone(), baud) {
            Ok(ui) => {
                ui.present();
                *window.borrow_mut() = Some(ui);
            }
            Err(error) => {
                eprintln!("启动失败：{error}");
                app.quit();
            }
        }
    });
    application.connect_shutdown(move |_| {
        if let Some(ui) = running.borrow_mut().take() {
            ui.shutdown();
        }
    });
    let signals = [libc::SIGINT, libc::SIGTERM].map(|signal| quit_on_signal(&application, signal));
    let result = application.run_with_args::<&str>(&[]);
    for signal in signals {
        signal.remove();
    }
    result
}

fn quit_on_signal(application: &gtk::Application, signal: libc::c_int) -> glib::SourceId {
    extern "C" {
        fn g_unix_signal_add_full(
            priority: libc::c_int,
            signal: libc::c_int,
            callback: extern "C" fn(*mut libc::c_void) -> libc::c_int,
            data: *mut libc::c_void,
            destroy: extern "C" fn(*mut libc::c_void),
        ) -> libc::c_uint;
    }
    extern "C" fn quit(data: *mut libc::c_void) -> libc::c_int {
        // GLib delivers this on the main loop and owns the boxed reference until source removal.
        unsafe { &*data.cast::<gtk::Application>() }.quit();
        1
    }
    extern "C" fn destroy(data: *mut libc::c_void) {
        drop(unsafe { Box::from_raw(data.cast::<gtk::Application>()) });
    }
    let data = Box::into_raw(Box::new(application.clone())).cast();
    unsafe { from_glib(g_unix_signal_add_full(0, signal, quit, data, destroy)) }
}
