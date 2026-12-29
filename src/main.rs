#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::process::ExitCode;
use vrchat_screenshot_compressor::cli::{self, LaunchMode};
use vrchat_screenshot_compressor::gui;
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_UNKNOWN, GetFileType, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::core::w;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let rest = args.get(1..).unwrap_or_default();
    match cli::launch_mode(rest) {
        LaunchMode::Cli => {
            attach_parent_console();
            cli::run_cli_os(rest)
        }
        LaunchMode::Gui(paths) => {
            gui::run_gui(paths);
            ExitCode::SUCCESS
        }
    }
}

/// 呼び出し元のコンソールに標準出力と標準エラーを接続する。
/// リダイレクト済みのハンドルは、AttachConsole に差し替えられても元に戻す。
fn attach_parent_console() {
    // SAFETY: 取得したハンドルは有効性を確認してから使い、開いた CONOUT$ は標準ハンドルとしてプロセス終了まで保持する。
    unsafe {
        let streams = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| (id, usable_std_handle(id)));
        let attached = AttachConsole(ATTACH_PARENT_PROCESS) != 0;
        for (id, redirected) in streams {
            if let Some(handle) = redirected {
                SetStdHandle(id, handle);
            } else if attached {
                let console = CreateFileW(
                    w!("CONOUT$"),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                );
                if console != INVALID_HANDLE_VALUE {
                    SetStdHandle(id, console);
                }
            }
        }
    }
}

unsafe fn usable_std_handle(id: STD_HANDLE) -> Option<HANDLE> {
    unsafe {
        let handle = GetStdHandle(id);
        (!handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && GetFileType(handle) != FILE_TYPE_UNKNOWN)
            .then_some(handle)
    }
}
