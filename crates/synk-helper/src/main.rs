//! The admin helper's exe; see the library for what it does.

#![windows_subsystem = "windows"]

fn main() {
    let code = synk_helper::run(std::env::args_os().skip(1));
    std::process::exit(code.cast_signed())
}
