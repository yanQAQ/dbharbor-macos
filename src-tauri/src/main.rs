// 阻止发布版在 Windows 上弹出控制台窗口；macOS 上无影响。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    dbharbor_lib::run();
}
