#![windows_subsystem = "windows"]
mod bluetooth;
mod models;
mod native_interop;
mod theme;
mod window;
fn main() {
    window::run();
}
