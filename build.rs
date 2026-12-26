fn main() {
    pkg_config::Config::new()
        .atleast_version("0.68")
        .probe("vte-2.91")
        .expect("GTK 3 VTE development files are required (libvte-2.91-dev on Ubuntu)");
}
