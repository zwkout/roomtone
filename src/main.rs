#![windows_subsystem = "windows"]

mod app;
mod artwork;
mod discord;
mod identity;
mod log;
mod monitor;
mod provider;
mod settings;
mod smtc;
mod sonos;
mod util;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

fn main() {
    // 二重起動すると SMTC のセッションと Discord の表示が取り合いになる
    let _mutex = unsafe { CreateMutexW(None, true, w!(r"Local\Roomtone.Tray")) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    // メディアパネルのアプリ名とアイコンのための名乗り. SMTC を作る前に必要
    identity::apply_to_process();

    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current().name().unwrap_or("main").to_string();
        error!("想定外のエラー ({thread}): {info}");
    }));

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    info!("起動 (v{})", env!("CARGO_PKG_VERSION"));
    app::run();
    info!("終了");
}
