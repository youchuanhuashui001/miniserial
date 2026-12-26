use gtk::{
    gdk,
    glib::{
        self,
        translate::{from_glib_full, from_glib_none, ToGlibPtr},
    },
    pango, Widget,
};
use std::{ffi::CString, ptr, slice};

// The Jammy system library exposes a GTK 3 widget. All access stays on the GTK thread.
type Vte = gtk::ffi::GtkWidget;
type Regex = libc::c_void;

extern "C" {
    fn vte_terminal_new() -> *mut Vte;
    fn vte_terminal_feed(terminal: *mut Vte, data: *const u8, length: isize);
    fn vte_terminal_set_scrollback_lines(terminal: *mut Vte, lines: libc::c_long);
    fn vte_terminal_set_colors(
        terminal: *mut Vte,
        fg: *const gdk::ffi::GdkRGBA,
        bg: *const gdk::ffi::GdkRGBA,
        palette: *const gdk::ffi::GdkRGBA,
        size: usize,
    );
    fn vte_terminal_set_font(terminal: *mut Vte, font: *const pango::ffi::PangoFontDescription);
    fn vte_terminal_set_scroll_on_output(terminal: *mut Vte, enabled: libc::c_int);
    fn vte_terminal_set_scroll_on_keystroke(terminal: *mut Vte, enabled: libc::c_int);
    fn vte_terminal_reset(terminal: *mut Vte, clear_tabs: libc::c_int, clear_history: libc::c_int);
    fn vte_terminal_get_has_selection(terminal: *mut Vte) -> libc::c_int;
    fn vte_terminal_copy_clipboard_format(terminal: *mut Vte, format: libc::c_int);
    fn vte_terminal_write_contents_sync(
        terminal: *mut Vte,
        stream: *mut gtk::gio::ffi::GOutputStream,
        flags: libc::c_int,
        cancel: *mut gtk::gio::ffi::GCancellable,
        error: *mut *mut glib::ffi::GError,
    ) -> libc::c_int;
    fn vte_terminal_search_set_regex(terminal: *mut Vte, regex: *mut Regex, flags: u32);
    fn vte_terminal_search_set_wrap_around(terminal: *mut Vte, enabled: libc::c_int);
    fn vte_terminal_search_find_next(terminal: *mut Vte) -> libc::c_int;
    fn vte_regex_new_for_search(
        pattern: *const libc::c_char,
        length: isize,
        flags: u32,
        error: *mut *mut glib::ffi::GError,
    ) -> *mut Regex;
    fn vte_regex_unref(regex: *mut Regex) -> *mut Regex;
}

pub struct Terminal(pub Widget);

impl Terminal {
    pub fn new() -> Self {
        // VTE returns a floating GObject reference, as other GTK widget constructors do.
        let terminal = Self(unsafe { from_glib_none(vte_terminal_new()) });
        let fg = gdk::RGBA::new(0.83, 0.86, 0.90, 1.0);
        let bg = gdk::RGBA::new(0.067, 0.082, 0.106, 1.0);
        unsafe {
            vte_terminal_set_colors(
                terminal.ptr(),
                fg.to_glib_none().0,
                bg.to_glib_none().0,
                ptr::null(),
                0,
            );
            vte_terminal_set_scrollback_lines(terminal.ptr(), 10_000);
            vte_terminal_search_set_wrap_around(terminal.ptr(), 1);
            vte_terminal_set_scroll_on_keystroke(terminal.ptr(), 0);
        }
        terminal
    }

    fn ptr(&self) -> *mut Vte {
        self.0.to_glib_none().0
    }
    pub fn feed(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            unsafe { vte_terminal_feed(self.ptr(), bytes.as_ptr(), bytes.len() as isize) };
        }
    }
    pub fn reset(&self) {
        unsafe { vte_terminal_reset(self.ptr(), 1, 1) };
    }
    pub fn scroll_on_output(&self, enabled: bool) {
        unsafe { vte_terminal_set_scroll_on_output(self.ptr(), enabled.into()) };
    }
    pub fn font(&self, size: u32) {
        let font = pango::FontDescription::from_string(&format!("Monospace {size}px"));
        unsafe { vte_terminal_set_font(self.ptr(), font.to_glib_none().0) };
    }
    pub fn has_selection(&self) -> bool {
        unsafe { vte_terminal_get_has_selection(self.ptr()) != 0 }
    }
    pub fn copy(&self) {
        // VTE_FORMAT_TEXT is 1 in the GTK 3 VTE API.
        unsafe { vte_terminal_copy_clipboard_format(self.ptr(), 1) };
    }
    pub fn contents(&self) -> Result<glib::Bytes, glib::Error> {
        use gtk::gio::prelude::*;
        let stream = gtk::gio::MemoryOutputStream::new_resizable();
        let mut error = ptr::null_mut();
        let written = unsafe {
            vte_terminal_write_contents_sync(
                self.ptr(),
                stream
                    .upcast_ref::<gtk::gio::OutputStream>()
                    .to_glib_none()
                    .0,
                0,
                ptr::null_mut(),
                &mut error,
            )
        };
        if written == 0 {
            return Err(unsafe { from_glib_full(error) });
        }
        stream.close(None::<&gtk::gio::Cancellable>)?;
        Ok(stream.steal_as_bytes())
    }

    pub fn find(&self, text: &str) -> Result<bool, String> {
        let literal = CString::new(format!("\\Q{}\\E", text.replace(r"\E", r"\E\\E\Q")))
            .map_err(|error| error.to_string())?;
        let mut error = ptr::null_mut();
        // VTE search uses PCRE2 with multiline matching.
        let regex =
            unsafe { vte_regex_new_for_search(literal.as_ptr(), -1, 0x0000_0400, &mut error) };
        if regex.is_null() {
            let error: glib::Error = unsafe { from_glib_full(error) };
            return Err(error.to_string());
        }
        unsafe {
            vte_terminal_search_set_regex(self.ptr(), regex, 0);
            vte_regex_unref(regex);
            Ok(vte_terminal_search_find_next(self.ptr()) != 0)
        }
    }

    pub fn connect_commit(&self, callback: impl Fn(&[u8]) + 'static) {
        type Callback = Box<dyn Fn(&[u8])>;
        unsafe extern "C" fn commit(
            _: *mut Vte,
            data: *const u8,
            length: u32,
            user: *mut libc::c_void,
        ) {
            // The signal length, not strlen, preserves keyboard-generated NUL bytes.
            if length != 0 && !data.is_null() {
                let callback = &*user.cast::<Callback>();
                callback(slice::from_raw_parts(data, length as usize));
            }
        }
        unsafe {
            glib::signal::connect_raw(
                self.ptr().cast(),
                c"commit".as_ptr(),
                Some(std::mem::transmute::<
                    unsafe extern "C" fn(*mut Vte, *const u8, u32, *mut libc::c_void),
                    unsafe extern "C" fn(),
                >(commit)),
                Box::into_raw(Box::new(Box::new(callback) as Callback)),
            );
        }
    }
}
