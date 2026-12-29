//! 設定ダイアログの `[ライセンス...]` から開く、モーダルのライセンス一覧ウィンドウ。

use super::theme::{self, ControlKind, ThemeMode, WindowTheme};
use super::win::*;
use std::cell::{Cell, RefCell};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, FillRect, HDC};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{EM_SETLIMITTEXT, EM_SETSEL, WC_BUTTONW, WC_EDITW};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

const LICENSES: &str = include_str!("../../THIRD_PARTY_LICENSES.txt");

const CLASS_NAME: PCWSTR = w!("VRChatScreenshotCompressorLicenses");
const WIDTH: i32 = 600;
const HEIGHT: i32 = 460;
const MIN_WIDTH: i32 = 320;
const MIN_HEIGHT: i32 = 200;
const MARGIN: i32 = 16;
const BUTTON_WIDTH: i32 = 94;
const BUTTON_HEIGHT: i32 = 30;
const STYLE: u32 = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

const ID_TEXT: i32 = 300;
const TEXT_LIMIT: usize = 1_048_576;
/// Ctrl+A が WM_CHAR で届くときの文字コード。
const CTRL_A: WPARAM = 1;

struct Dialog {
    done: Cell<bool>,
    fonts: RefCell<Fonts>,
    theme: WindowTheme,
}

/// 閉じられるまで戻らない。
pub fn show(parent: HWND) {
    // SAFETY: ダイアログの寿命はこの関数内に収まり、USERDATA が指す Dialog はウィンドウの破棄後に解放される。
    unsafe {
        register_class();
        let dpi = GetDpiForWindow(parent) as i32;
        let dialog = Box::new(Dialog {
            done: Cell::new(false),
            fonts: RefCell::new(Fonts::new(dpi)),
            theme: WindowTheme::new(),
        });

        let bounds = window_rect(parent, dpi);
        let hwnd = CreateWindowExW(
            EX_STYLE,
            CLASS_NAME,
            w!("ライセンス情報"),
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
            return;
        }
        apply_fonts(hwnd, &dialog);
        arrange(hwnd);

        EnableWindow(parent, 0);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(child(hwnd, ID_TEXT));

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
    }
}

/// エディットコントロールは CRLF だけを改行として表示する。
fn normalize_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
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

/// クライアント領域の論理サイズから、枠を含むウィンドウの幅と高さを求める。
fn window_size(width: i32, height: i32, dpi: i32) -> (i32, i32) {
    let mut size = rect(0, 0, scale(width, dpi), scale(height, dpi));
    // SAFETY: 渡すのはローカル変数へのポインタ。
    unsafe { AdjustWindowRectExForDpi(&mut size, STYLE, 0, EX_STYLE, dpi as u32) };
    (size.right - size.left, size.bottom - size.top)
}

fn window_rect(parent: HWND, dpi: i32) -> RECT {
    let mut owner = RECT::default();
    // SAFETY: 渡すのはローカル変数へのポインタ。
    unsafe { GetWindowRect(parent, &mut owner) };
    let center = POINT {
        x: (owner.left + owner.right) / 2,
        y: (owner.top + owner.bottom) / 2,
    };
    let work = work_area_at(center);
    let (width, height) = window_size(WIDTH, HEIGHT, dpi);
    let width = width.min(work.right - work.left);
    let height = height.min(work.bottom - work.top);
    let (x, y) = clamp_position(
        center.x - width / 2,
        center.y - height / 2,
        width,
        height,
        &work,
    );
    rect(x, y, x + width, y + height)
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
                create_controls(hwnd);
                apply_theme(hwnd, dialog.theme.current().mode);
                0
            }
            // 別のウィンドウから戻ったときも、続けてキーボードでスクロールできるようにする。
            WM_SETFOCUS => {
                SetFocus(child(hwnd, ID_TEXT));
                0
            }
            WM_SIZE => {
                arrange(hwnd);
                0
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd) as i32;
                let (width, height) = window_size(MIN_WIDTH, MIN_HEIGHT, dpi);
                info.ptMinTrackSize = POINT {
                    x: width,
                    y: height,
                };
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
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN if dialog.theme.current().mode.is_dark() => {
                let theme = dialog.theme.current();
                // 読み取り専用のエディットは WM_CTLCOLORSTATIC を送る。
                if lparam as HWND == child(hwnd, ID_TEXT) {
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
                // IsDialogMessageW は Enter キーを IDOK、Esc キーを IDCANCEL として送る。
                if matches!((wparam & 0xffff) as i32, IDOK | IDCANCEL) {
                    dialog.done.set(true);
                }
                0
            }
            WM_DPICHANGED => {
                let old = dialog.fonts.replace(Fonts::new((wparam & 0xffff) as i32));
                place(hwnd, &*(lparam as *const RECT));
                apply_fonts(hwnd, dialog);
                arrange(hwnd);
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

fn create_controls(hwnd: HWND) {
    let tab_stop = WS_VISIBLE | WS_TABSTOP;
    let edit = create_child(
        hwnd,
        WC_EDITW,
        "",
        tab_stop | WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        WS_EX_CLIENTEDGE,
        ID_TEXT,
    );
    // SAFETY: edit_proc は 'static で、参照データを使わない。
    unsafe { SetWindowSubclass(edit, Some(edit_proc), 0, 0) };
    send(edit, EM_SETLIMITTEXT, TEXT_LIMIT, 0);
    set_text(edit, &normalize_crlf(LICENSES));
    send(edit, EM_SETSEL, 0, 0);
    create_child(
        hwnd,
        WC_BUTTONW,
        "閉じる",
        BS_DEFPUSHBUTTON as u32 | tab_stop,
        0,
        IDOK,
    );
}

unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_CHAR && wparam == CTRL_A {
        send(hwnd, EM_SETSEL, 0, -1);
        return 0;
    }
    // SAFETY: SetWindowSubclass で登録したプロシージャの中から、受け取った引数のまま呼んでいる。
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if message == WM_GETDLGCODE {
        // 複数行のエディットは Enter・Esc・Tab も自分で受け取り、フォーカスが移ると全文を選択させる。
        result & !((DLGC_WANTALLKEYS | DLGC_HASSETSEL) as LRESULT)
    } else {
        result
    }
}

fn apply_theme(hwnd: HWND, mode: ThemeMode) {
    theme::apply_window_dark_mode(hwnd, mode);
    // ControlKind::Field の DarkMode_CFD では、スクロールバーが暗くならない。
    for id in [ID_TEXT, IDOK] {
        theme::apply_control_theme(child(hwnd, id), ControlKind::PushButton, mode);
    }
    theme::redraw_all(hwnd);
}

fn apply_fonts(hwnd: HWND, dialog: &Dialog) {
    let fonts = dialog.fonts.borrow();
    for id in [ID_TEXT, IDOK] {
        send(child(hwnd, id), WM_SETFONT, fonts.normal.raw() as usize, 1);
    }
}

fn arrange(hwnd: HWND) {
    let mut client = RECT::default();
    // SAFETY: hwnd は有効なダイアログで、client はローカル変数。
    let dpi = unsafe {
        GetClientRect(hwnd, &mut client);
        GetDpiForWindow(hwnd)
    } as i32;
    let margin = scale(MARGIN, dpi);
    let (right, bottom) = (client.right - margin, client.bottom - margin);
    let button_top = bottom - scale(BUTTON_HEIGHT, dpi);
    place(
        child(hwnd, ID_TEXT),
        &rect(margin, margin, right, button_top - margin),
    );
    place(
        child(hwnd, IDOK),
        &rect(right - scale(BUTTON_WIDTH, dpi), button_top, right, bottom),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_text_contains_the_app_and_bundled_library_licenses() {
        for expected in ["MIT License", "libwebp", "libjxl"] {
            assert!(LICENSES.contains(expected), "{expected}");
        }
        assert!(normalize_crlf(LICENSES).encode_utf16().count() < TEXT_LIMIT);
    }

    #[test]
    fn line_breaks_are_normalized_to_crlf() {
        for (input, expected) in [
            ("", ""),
            ("a", "a"),
            ("a\nb\n", "a\r\nb\r\n"),
            ("a\r\nb\r\n", "a\r\nb\r\n"),
            ("a\nb\r\nc\n\r\n\nd", "a\r\nb\r\nc\r\n\r\n\r\nd"),
        ] {
            assert_eq!(normalize_crlf(input), expected, "{input:?}");
        }
    }
}
