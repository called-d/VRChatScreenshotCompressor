//! `[⚙]` から開くモーダルの設定ダイアログ。

use super::theme::{self, ControlKind, ThemeMode, WindowTheme};
use super::win::*;
use crate::config;
use crate::types::AppConfig;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, MAX_PATH, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, FillRect, HDC};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{WC_BUTTONW, WC_EDITW, WC_STATICW};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::{
    BFFM_INITIALIZED, BFFM_SETSELECTIONW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
    GPFIDL_DEFAULT, SHBrowseForFolderW, SHGetPathFromIDListEx,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

const CLASS_NAME: PCWSTR = w!("VRChatScreenshotCompressorSettings");
const WIDTH: i32 = 440;
const HEIGHT: i32 = 274;
const STYLE: u32 = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

const ID_JSONL: i32 = 200;
const ID_FOLDER_LABEL: i32 = 201;
const ID_FOLDER: i32 = 202;
const ID_BROWSE: i32 = 203;
const ID_AUTO: i32 = 204;
const ID_FOLDER_STATE: i32 = 205;
const ID_ORIGINAL_LABEL: i32 = 206;
const ID_TRASH: i32 = 207;
const ID_KEEP: i32 = 208;
const ID_LICENSES: i32 = 209;

/// 論理座標での `(ID, left, top, right, bottom)`。
const PLACEMENT: [(i32, i32, i32, i32, i32); 12] = [
    (ID_JSONL, 16, 14, 424, 38),
    (ID_FOLDER_LABEL, 16, 50, 424, 70),
    (ID_FOLDER, 16, 72, 424, 96),
    (ID_BROWSE, 16, 104, 104, 132),
    (ID_AUTO, 112, 104, 232, 132),
    (ID_FOLDER_STATE, 242, 108, 424, 128),
    (ID_ORIGINAL_LABEL, 16, 148, 424, 168),
    (ID_TRASH, 24, 170, 184, 194),
    (ID_KEEP, 192, 170, 400, 194),
    (ID_LICENSES, 16, 226, 132, 256),
    (IDOK, 228, 226, 322, 256),
    (IDCANCEL, 330, 226, 424, 256),
];

struct Dialog {
    vrc_dir: RefCell<Option<PathBuf>>,
    initial: AppConfig,
    accepted: RefCell<Option<AppConfig>>,
    done: Cell<bool>,
    fonts: RefCell<Fonts>,
    theme: WindowTheme,
}

/// OK で閉じられたときだけ、変更後の設定を返す。
pub fn show(parent: HWND, current: &AppConfig) -> Option<AppConfig> {
    // SAFETY: ダイアログの寿命はこの関数内に収まり、USERDATA が指す Dialog はウィンドウの破棄後に解放される。
    unsafe {
        register_class();
        let dpi = GetDpiForWindow(parent) as i32;
        let dialog = Box::new(Dialog {
            vrc_dir: RefCell::new(current.vrc_dir_override.clone()),
            initial: current.clone(),
            accepted: RefCell::new(None),
            done: Cell::new(false),
            fonts: RefCell::new(Fonts::new(dpi)),
            theme: WindowTheme::new(),
        });

        let bounds = window_rect(parent, dpi);
        let hwnd = CreateWindowExW(
            EX_STYLE,
            CLASS_NAME,
            w!("設定"),
            STYLE,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            parent,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            (&raw const *dialog).cast(),
        );
        if hwnd.is_null() {
            return None;
        }
        arrange(hwnd, &dialog);
        refresh_folder(hwnd, &dialog);

        EnableWindow(parent, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(child(hwnd, ID_JSONL));

        let mut msg = std::mem::zeroed::<MSG>();
        while !dialog.done.get() {
            let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if result == 0 {
                PostQuitMessage(msg.wParam as i32);
            }
            if result <= 0 {
                break;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // 親が無効のままダイアログを破棄すると、別アプリのウィンドウが前面に来てしまう。
        EnableWindow(parent, 1);
        DestroyWindow(hwnd);
        SetForegroundWindow(parent);
        dialog.accepted.take()
    }
}

unsafe fn register_class() {
    // SAFETY: 登録済みの場合は失敗するだけで、既存のクラスがそのまま使われる。
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(std::ptr::null()),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as usize as _,
            lpszClassName: CLASS_NAME,
            ..std::mem::zeroed()
        };
        RegisterClassExW(&class);
    }
}

unsafe fn window_rect(parent: HWND, dpi: i32) -> RECT {
    // SAFETY: 渡すのはすべてローカル変数へのポインタ。
    unsafe {
        let mut size = rect(0, 0, scale(WIDTH, dpi), scale(HEIGHT, dpi));
        AdjustWindowRectExForDpi(&mut size, STYLE, 0, EX_STYLE, dpi as u32);
        let (width, height) = (size.right - size.left, size.bottom - size.top);
        let mut owner = RECT::default();
        GetWindowRect(parent, &mut owner);
        let center = POINT {
            x: (owner.left + owner.right) / 2,
            y: (owner.top + owner.bottom) / 2,
        };
        let (x, y) = clamp_position(
            center.x - width / 2,
            center.y - height / 2,
            width,
            height,
            &work_area_at(center),
        );
        rect(x, y, x + width, y + height)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE で設定したポインタは、show が DestroyWindow を呼び終えるまで有効。
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let Some(dialog) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog).as_ref()
        else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_CREATE => {
                create_controls(hwnd, &dialog.initial);
                apply_theme(hwnd, dialog.theme.current().mode);
                0
            }
            // ライトモードでは、システムの既定色で描画させる。
            WM_ERASEBKGND if dialog.theme.current().mode.is_dark() => {
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                let theme = dialog.theme.current();
                FillRect(wparam as HDC, &client, theme.window_brush.raw());
                1
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT
                if dialog.theme.current().mode.is_dark() =>
            {
                let theme = dialog.theme.current();
                // 読み取り専用のエディットは WM_CTLCOLORSTATIC を送る。
                if lparam as HWND == child(hwnd, ID_FOLDER) {
                    theme.surface_colors(wparam as HDC)
                } else {
                    theme.window_colors(wparam as HDC)
                }
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                if dialog.theme.refresh() {
                    apply_theme(hwnd, dialog.theme.current().mode);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_COMMAND => {
                on_command(hwnd, dialog, (wparam & 0xffff) as i32);
                0
            }
            WM_DPICHANGED => {
                let old = dialog.fonts.replace(Fonts::new((wparam & 0xffff) as i32));
                place(hwnd, &*(lparam as *const RECT));
                arrange(hwnd, dialog);
                drop(old);
                0
            }
            WM_CLOSE => {
                dialog.done.set(true);
                0
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn create_controls(hwnd: HWND, initial: &AppConfig) {
    let tab_stop = WS_VISIBLE | WS_TABSTOP;
    let button = |text: &str, style: i32, extra: u32, id: i32| {
        create_child(
            hwnd,
            WC_BUTTONW,
            text,
            style as u32 | tab_stop | extra,
            0,
            id,
        );
    };
    let label = |text: &str, id: i32| {
        create_child(hwnd, WC_STATICW, text, WS_VISIBLE, 0, id);
    };
    button(
        "metadata.jsonl を各フォルダに記録する",
        BS_AUTOCHECKBOX,
        0,
        ID_JSONL,
    );
    label("VRChat スクリーンショットフォルダ", ID_FOLDER_LABEL);
    create_child(
        hwnd,
        WC_EDITW,
        "",
        tab_stop | (ES_READONLY | ES_AUTOHSCROLL) as u32,
        WS_EX_CLIENTEDGE,
        ID_FOLDER,
    );
    button("参照...", BS_PUSHBUTTON, 0, ID_BROWSE);
    button("自動検出に戻す", BS_PUSHBUTTON, 0, ID_AUTO);
    label("", ID_FOLDER_STATE);
    label("圧縮時の元ファイルの扱い", ID_ORIGINAL_LABEL);
    button("ごみ箱へ移動", BS_AUTORADIOBUTTON, WS_GROUP, ID_TRASH);
    button("元ファイルを残す", BS_AUTORADIOBUTTON, 0, ID_KEEP);
    button("ライセンス...", BS_PUSHBUTTON, WS_GROUP, ID_LICENSES);
    button("OK", BS_DEFPUSHBUTTON, 0, IDOK);
    button("キャンセル", BS_PUSHBUTTON, 0, IDCANCEL);

    set_checked(hwnd, ID_JSONL, initial.write_metadata_jsonl);
    set_checked(hwnd, ID_TRASH, initial.compress_replace_original);
    set_checked(hwnd, ID_KEEP, !initial.compress_replace_original);
}

fn apply_theme(hwnd: HWND, mode: ThemeMode) {
    theme::apply_window_dark_mode(hwnd, mode);
    for (id, kind) in [
        (ID_JSONL, ControlKind::Toggle),
        (ID_FOLDER, ControlKind::Field),
        (ID_BROWSE, ControlKind::PushButton),
        (ID_AUTO, ControlKind::PushButton),
        (ID_TRASH, ControlKind::Toggle),
        (ID_KEEP, ControlKind::Toggle),
        (ID_LICENSES, ControlKind::PushButton),
        (IDOK, ControlKind::PushButton),
        (IDCANCEL, ControlKind::PushButton),
    ] {
        theme::apply_control_theme(child(hwnd, id), kind, mode);
    }
    theme::redraw_all(hwnd);
}

fn arrange(hwnd: HWND, dialog: &Dialog) {
    // SAFETY: hwnd は有効なダイアログ。
    let dpi = unsafe { GetDpiForWindow(hwnd) } as i32;
    let fonts = dialog.fonts.borrow();
    for (id, left, top, right, bottom) in PLACEMENT {
        let control = child(hwnd, id);
        send(control, WM_SETFONT, fonts.normal.raw() as usize, 1);
        let s = |v| scale(v, dpi);
        place(control, &rect(s(left), s(top), s(right), s(bottom)));
    }
}

fn effective_dir(dialog: &Dialog) -> Option<PathBuf> {
    config::detect_vrc_screenshot_dir(&AppConfig {
        vrc_dir_override: dialog.vrc_dir.borrow().clone(),
        ..dialog.initial.clone()
    })
}

fn refresh_folder(hwnd: HWND, dialog: &Dialog) {
    let dir = effective_dir(dialog);
    let state = match (&*dialog.vrc_dir.borrow(), &dir) {
        (Some(manual), Some(dir)) if manual == dir => "（手動指定）",
        (Some(_), _) => "（指定先がないため自動検出）",
        (None, Some(dir)) if dir.is_dir() => "（自動検出）",
        (None, _) => "（フォルダが見つかりません）",
    };
    let text = dir.map(|d| d.display().to_string()).unwrap_or_default();
    set_text(child(hwnd, ID_FOLDER), &text);
    set_text(child(hwnd, ID_FOLDER_STATE), state);
}

fn on_command(hwnd: HWND, dialog: &Dialog, id: i32) {
    match id {
        ID_BROWSE => {
            if let Some(dir) = browse_folder(hwnd, effective_dir(dialog).as_deref()) {
                dialog.vrc_dir.replace(Some(dir));
                refresh_folder(hwnd, dialog);
            }
        }
        ID_AUTO => {
            dialog.vrc_dir.replace(None);
            refresh_folder(hwnd, dialog);
        }
        ID_LICENSES => {
            super::licenses::show(hwnd);
            // SAFETY: 無効な HWND なら失敗するだけで副作用はない。
            unsafe { SetFocus(child(hwnd, ID_LICENSES)) };
        }
        IDOK => {
            dialog.accepted.replace(Some(AppConfig {
                write_metadata_jsonl: is_checked(hwnd, ID_JSONL),
                compress_replace_original: is_checked(hwnd, ID_TRASH),
                vrc_dir_override: dialog.vrc_dir.borrow().clone(),
                ..dialog.initial.clone()
            }));
            dialog.done.set(true);
        }
        IDCANCEL => dialog.done.set(true),
        _ => {}
    }
}

fn browse_folder(owner: HWND, initial: Option<&Path>) -> Option<PathBuf> {
    let initial = initial.filter(|p| p.is_dir()).map(wide);
    let title = wide("VRChat のスクリーンショットフォルダを選択してください");
    let mut path = vec![0u16; 32768];
    let mut display_name = [0u16; MAX_PATH as usize];
    // SAFETY: Shell は info の iImage と display_name に書き込むため、どちらも可変の領域を渡す。
    // title と initial はダイアログが閉じるまで生存する。返された PIDL は CoTaskMemFree で解放する。
    unsafe {
        let mut info = BROWSEINFOW {
            hwndOwner: owner,
            pszDisplayName: display_name.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            lpfn: Some(browse_callback),
            lParam: initial.as_ref().map_or(0, |p| p.as_ptr() as LPARAM),
            ..std::mem::zeroed()
        };
        let pidl = SHBrowseForFolderW(&raw mut info);
        if pidl.is_null() {
            return None;
        }
        let ok =
            SHGetPathFromIDListEx(pidl, path.as_mut_ptr(), path.len() as u32, GPFIDL_DEFAULT) != 0;
        CoTaskMemFree(pidl.cast());
        let len = path.iter().position(|&c| c == 0).unwrap_or(0);
        (ok && len > 0).then(|| PathBuf::from(OsString::from_wide(&path[..len])))
    }
}

unsafe extern "system" fn browse_callback(
    hwnd: HWND,
    message: u32,
    _lparam: LPARAM,
    initial: LPARAM,
) -> i32 {
    if message == BFFM_INITIALIZED && initial != 0 {
        send(hwnd, BFFM_SETSELECTIONW, 1, initial);
    }
    0
}
