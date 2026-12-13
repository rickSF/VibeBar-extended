#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if vibebar_lib::run_statusline_capture_if_requested() {
        return;
    }
    vibebar_lib::run()
}
