//! `(i)` から開く、未圧縮 PNG の枚数と容量をフォルダ別に表示するモーダルウィンドウ。

use super::theme::{self, ControlKind, ThemeMode, WindowTheme};
use super::win::*;
use super::worker::Query;
use crate::cli::{error_text, format_bytes, format_count};
use crate::config;
use crate::pipeline;
use crate::types::{AppConfig, FolderScanSummary, FolderSummary};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, FillRect, FrameRect, GetSysColorBrush, HDC,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX, SS_PATHELLIPSIS};
use windows_sys::Win32::UI::Controls::{
    EM_GETFIRSTVISIBLELINE, EM_GETRECT, EM_LINESCROLL, EM_SETMARGINS, EM_SETSEL, WC_BUTTONW,
    WC_EDITW, WC_STATICW,
};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

const CLASS_NAME: PCWSTR = w!("VRChatScreenshotCompressorSummary");
const WIDTH: i32 = 520;
const HEIGHT: i32 = 400;
const MIN_WIDTH: i32 = 360;
const MIN_HEIGHT: i32 = 240;
const MARGIN: i32 = 16;
const LABEL_HEIGHT: i32 = 20;
const BUTTON_WIDTH: i32 = 94;
const BUTTON_HEIGHT: i32 = 30;
const STYLE: u32 = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

const ID_FOLDER: i32 = 400;
const ID_TOTAL: i32 = 401;
const ID_LIST: i32 = 402;
const ID_RELOAD: i32 = 403;
const CONTROLS: [i32; 5] = [ID_FOLDER, ID_TOTAL, ID_LIST, ID_RELOAD, IDOK];

const SCAN_TIMER: usize = 1;
const SCAN_POLL_MS: u32 = 200;
/// Ctrl+A が WM_CHAR で届くときの文字コード。
const CTRL_A: WPARAM = 1;

/// 一覧の各列の幅。半角 1 文字を 1 とする。
const PATH_COLUMNS: usize = 24;
const MIN_PATH_COLUMNS: usize = 8;
const COUNT_COLUMNS: usize = 11;
const SIZE_COLUMNS: usize = 12;
const COUNT_UNIT: &str = " 枚";

struct DialogFonts {
    ui: Fonts,
    mono: GdiObject,
    mono_width: i32,
}

impl DialogFonts {
    fn new(dpi: i32) -> Self {
        let (mono, mono_width) = mono_font(dpi);
        Self {
            ui: Fonts::new(dpi),
            mono,
            mono_width,
        }
    }
}

struct Dialog {
    config: AppConfig,
    scan: Query<Option<FolderScanSummary>>,
    folders: RefCell<Vec<FolderSummary>>,
    /// 一覧の枠。クライアント領域の座標で表す。
    list_frame: Cell<RECT>,
    /// 一覧を整形したときの桁数。
    columns: Cell<usize>,
    done: Cell<bool>,
    destroyed: Cell<bool>,
    fonts: RefCell<DialogFonts>,
    theme: WindowTheme,
}

impl Dialog {
    fn finish(&self) {
        if !self.done.replace(true) {
            // 別スレッドからの SendMessage を GetMessageW 内で処理した場合もループを抜ける。
            // SAFETY: NULL 宛てなので現在のスレッドのキューに入る。
            unsafe { PostMessageW(std::ptr::null_mut(), WM_NULL, 0, 0) };
        }
    }
}

fn create(parent: HWND, config: AppConfig) -> Option<(HWND, Rc<Dialog>)> {
    // SAFETY: 呼び出し元とウィンドウがそれぞれ Dialog への参照を保持する。
    unsafe {
        register_class();
        let dpi = GetDpiForWindow(parent) as i32;
        if dpi == 0 {
            return None;
        }
        let dialog = Rc::new(Dialog {
            config,
            scan: Query::new(),
            folders: RefCell::default(),
            list_frame: Cell::new(RECT::default()),
            columns: Cell::new(0),
            done: Cell::new(false),
            destroyed: Cell::new(false),
            fonts: RefCell::new(DialogFonts::new(dpi)),
            theme: WindowTheme::new(),
        });

        let bounds = window_rect(parent, dpi);
        let hwnd = CreateWindowExW(
            EX_STYLE,
            CLASS_NAME,
            w!("未圧縮 PNG の要約"),
            STYLE,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            parent,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            (&raw const dialog).cast(),
        );
        if hwnd.is_null() {
            return None;
        }
        apply_fonts(hwnd, &dialog);
        arrange(hwnd, &dialog);
        start_scan(hwnd, &dialog);
        Some((hwnd, dialog))
    }
}

/// メインのメッセージループを続行できる場合に true を返す。
pub fn show(parent: HWND, config: AppConfig) -> bool {
    // SAFETY: 作成したスレッドでメッセージを処理し、親の状態を戻してから破棄する。
    unsafe {
        let Some((hwnd, dialog)) = create(parent, config) else {
            message_box(
                parent,
                "要約ウィンドウを作成できませんでした。",
                MB_OK | MB_ICONERROR,
            );
            return true;
        };

        let was_enabled = EnableWindow(parent, 0) == 0;
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(child(hwnd, ID_LIST));

        let mut msg = std::mem::zeroed::<MSG>();
        let mut resume = true;
        while !dialog.done.get() {
            let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if result <= 0 {
                resume = false;
                PostQuitMessage(if result == 0 { msg.wParam as i32 } else { 1 });
                break;
            }
            if dialog.destroyed.get() || IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // 親が無効のままダイアログを破棄すると、別アプリのウィンドウが前面に来てしまう。
        if was_enabled && IsWindow(parent) != 0 {
            EnableWindow(parent, 1);
        }
        if !dialog.destroyed.get() {
            DestroyWindow(hwnd);
        }
        if resume && was_enabled && IsWindow(parent) != 0 {
            SetForegroundWindow(parent);
        }
        resume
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
    // SAFETY: WM_NCCREATE で Rc の参照を 1 つ取得し、WM_NCDESTROY で返す。
    // show はメッセージ処理の途中で破棄された場合にも、ループを抜けるまで参照を保持する。
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            let owner = &*create.lpCreateParams.cast::<Rc<Dialog>>();
            let ptr = Rc::into_raw(Rc::clone(owner));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != ptr as isize {
                drop(Rc::from_raw(ptr));
                return 0;
            }
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog;
        let Some(dialog) = ptr.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_CREATE => {
                if !create_controls(hwnd) {
                    return -1;
                }
                apply_theme(hwnd, dialog.theme.current().mode);
                0
            }
            // 別のウィンドウから戻ったときも、続けてキーボードでスクロールできるようにする。
            WM_SETFOCUS => {
                SetFocus(child(hwnd, ID_LIST));
                0
            }
            WM_SIZE => {
                arrange(hwnd, dialog);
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
            WM_ERASEBKGND => {
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                let theme = dialog.theme.current();
                // ライトモードでは、コントロールの背景と同じシステムの既定色にする。
                let background = if theme.mode.is_dark() {
                    theme.window_brush.raw()
                } else {
                    GetSysColorBrush(COLOR_BTNFACE)
                };
                FillRect(wparam as HDC, &client, background);
                // WS_EX_CLIENTEDGE の枠は、ダークモードでも白く描画される。
                let border = GdiObject::brush(theme.palette.control_border);
                FrameRect(wparam as HDC, &dialog.list_frame.get(), border.raw());
                1
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN if dialog.theme.current().mode.is_dark() => {
                let theme = dialog.theme.current();
                // 読み取り専用のエディットは WM_CTLCOLORSTATIC を送る。
                if lparam as HWND == child(hwnd, ID_LIST) {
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
            WM_TIMER if wparam == SCAN_TIMER => {
                receive_scan(hwnd, dialog);
                0
            }
            WM_COMMAND => {
                // IsDialogMessageW は Enter キーを IDOK、Esc キーを IDCANCEL として送る。
                match (wparam & 0xffff) as i32 {
                    IDOK | IDCANCEL => dialog.finish(),
                    ID_RELOAD => start_scan(hwnd, dialog),
                    _ => {}
                }
                0
            }
            WM_DPICHANGED => {
                let old = dialog
                    .fonts
                    .replace(DialogFonts::new((wparam & 0xffff) as i32));
                place(hwnd, &*(lparam as *const RECT));
                apply_fonts(hwnd, dialog);
                arrange(hwnd, dialog);
                drop(old);
                0
            }
            WM_CLOSE => {
                dialog.finish();
                0
            }
            WM_DESTROY => {
                dialog.finish();
                dialog.scan.cancel();
                KillTimer(hwnd, SCAN_TIMER);
                0
            }
            WM_NCDESTROY => {
                dialog.destroyed.set(true);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Rc::from_raw(ptr));
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn create_controls(hwnd: HWND) -> bool {
    let tab_stop = WS_VISIBLE | WS_TABSTOP;
    for (id, ellipsis) in [(ID_FOLDER, SS_PATHELLIPSIS), (ID_TOTAL, SS_ENDELLIPSIS)] {
        let style = WS_VISIBLE | SS_NOPREFIX | ellipsis;
        create_child(hwnd, WC_STATICW, "", style, 0, id);
    }
    let list = create_child(
        hwnd,
        WC_EDITW,
        "",
        tab_stop
            | WS_VSCROLL
            | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_AUTOHSCROLL) as u32,
        0,
        ID_LIST,
    );
    // SAFETY: list_proc は 'static で、参照データを使わない。
    if list.is_null() || unsafe { SetWindowSubclass(list, Some(list_proc), 0, 0) } == 0 {
        return false;
    }
    for (id, text, style) in [
        (ID_RELOAD, "再読み込み", BS_PUSHBUTTON),
        (IDOK, "閉じる", BS_DEFPUSHBUTTON),
    ] {
        create_child(hwnd, WC_BUTTONW, text, style as u32 | tab_stop, 0, id);
    }
    CONTROLS.iter().all(|&id| !child(hwnd, id).is_null())
}

unsafe extern "system" fn list_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        // SAFETY: 登録時と同じプロシージャと ID を指定する。
        unsafe { RemoveWindowSubclass(hwnd, Some(list_proc), id) };
    }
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
    for id in [ID_LIST, ID_RELOAD, IDOK] {
        theme::apply_control_theme(child(hwnd, id), ControlKind::PushButton, mode);
    }
    theme::redraw_all(hwnd);
}

fn apply_fonts(hwnd: HWND, dialog: &Dialog) {
    for id in CONTROLS {
        let fonts = dialog.fonts.borrow();
        let font = if id == ID_LIST {
            fonts.mono.raw()
        } else {
            fonts.ui.normal.raw()
        };
        drop(fonts);
        send(child(hwnd, id), WM_SETFONT, font as usize, 1);
    }
}

fn arrange(hwnd: HWND, dialog: &Dialog) {
    let mut client = RECT::default();
    // SAFETY: hwnd は有効なダイアログで、client はローカル変数。
    let dpi = unsafe {
        GetClientRect(hwnd, &mut client);
        GetDpiForWindow(hwnd)
    } as i32;
    let s = |v| scale(v, dpi);
    let (left, right) = (s(MARGIN), client.right - s(MARGIN));
    let bottom = client.bottom - s(MARGIN);
    let button_top = bottom - s(BUTTON_HEIGHT);
    let folder_top = s(12);
    let total_top = folder_top + s(LABEL_HEIGHT);
    let list_top = total_top + s(LABEL_HEIGHT + 6);
    let frame = rect(left, list_top, right, button_top - s(12));
    dialog.list_frame.set(frame);
    for (id, rc) in [
        (
            ID_FOLDER,
            rect(left, folder_top, right, folder_top + s(LABEL_HEIGHT)),
        ),
        (
            ID_TOTAL,
            rect(left, total_top, right, total_top + s(LABEL_HEIGHT)),
        ),
        (
            ID_LIST,
            rect(
                frame.left + 1,
                frame.top + 1,
                frame.right - 1,
                frame.bottom - 1,
            ),
        ),
        (
            ID_RELOAD,
            rect(left, button_top, left + s(BUTTON_WIDTH), bottom),
        ),
        (
            IDOK,
            rect(right - s(BUTTON_WIDTH), button_top, right, bottom),
        ),
    ] {
        place(child(hwnd, id), &rc);
    }
    let margin = s(4) as LPARAM;
    send(
        child(hwnd, ID_LIST),
        EM_SETMARGINS,
        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
        margin << 16 | margin,
    );
    // 一覧の枠と、省略記号の付いた文字列は、大きさが変わると全体を描き直す必要がある。
    theme::redraw_all(hwnd);
    if visible_columns(hwnd, dialog) != dialog.columns.get() {
        show_folders(hwnd, dialog);
    }
}

fn visible_columns(hwnd: HWND, dialog: &Dialog) -> usize {
    let mut rc = RECT::default();
    let list = child(hwnd, ID_LIST);
    send(list, EM_GETRECT, 0, &raw mut rc as LPARAM);
    ((rc.right - rc.left).max(0) / dialog.fonts.borrow().mono_width) as usize
}

fn show_folders(hwnd: HWND, dialog: &Dialog) {
    let list = child(hwnd, ID_LIST);
    let columns = visible_columns(hwnd, dialog);
    dialog.columns.set(columns);
    let folders = dialog.folders.borrow();
    // フォルダが見つからないときの案内文を消さない。
    if folders.is_empty() {
        return;
    }
    let rows = format_rows(&folders, columns);
    drop(folders);
    let first_line = send(list, EM_GETFIRSTVISIBLELINE, 0, 0);
    set_text(list, &rows);
    send(list, EM_LINESCROLL, 0, first_line);
}

fn start_scan(hwnd: HWND, dialog: &Dialog) {
    // 前のスキャンが完了する前でも再読み込みできる。
    // SAFETY: hwnd はダイアログ。未登録のタイマーなら何も起きない。
    unsafe { KillTimer(hwnd, SCAN_TIMER) };
    dialog.scan.cancel();
    dialog.folders.take();
    let set = |id: i32, text: &str| set_text(child(hwnd, id), text);
    set(ID_LIST, "");
    set(ID_FOLDER, "対象フォルダを確認しています...");
    set(ID_TOTAL, "スキャン中...");
    let config = dialog.config.clone();
    let started = dialog.scan.start(move |cancel| {
        let Some(dir) = config::detect_vrc_screenshot_dir(&config) else {
            return Ok(None);
        };
        pipeline::check_cancel(Some(&cancel))?;
        if !dir.try_exists()? {
            return Ok(None);
        }
        pipeline::scan_uncompressed_pngs_by_folder(&dir, Some(cancel)).map(Some)
    });
    if let Err(error) = started {
        set(ID_FOLDER, "");
        set(ID_TOTAL, &format!("集計を開始できませんでした: {error}"));
        return;
    }
    // SAFETY: 再読み込み・完了・破棄時に停止する。
    if unsafe { SetTimer(hwnd, SCAN_TIMER, SCAN_POLL_MS, None) } == 0 {
        dialog.scan.cancel();
        set(ID_FOLDER, "");
        set(ID_TOTAL, "集計用タイマーを開始できませんでした");
    }
}

fn receive_scan(hwnd: HWND, dialog: &Dialog) {
    let Some(result) = dialog.scan.take() else {
        return;
    };
    // SAFETY: 動いていないタイマーを止めても失敗するだけ。
    unsafe { KillTimer(hwnd, SCAN_TIMER) };
    let set = |id: i32, text: &str| set_text(child(hwnd, id), text);
    match result {
        Ok(Some(summary)) => {
            set(
                ID_FOLDER,
                &format!("対象フォルダ: {}", summary.root.display()),
            );
            set(ID_TOTAL, &total_text(&summary));
            dialog.folders.replace(summary.folders);
            show_folders(hwnd, dialog);
        }
        Ok(None) => {
            set(ID_FOLDER, "対象フォルダ: （見つかりません）");
            set(
                ID_TOTAL,
                "VRChat のスクリーンショットフォルダが見つかりませんでした",
            );
            set(
                ID_LIST,
                "メイン画面右下の設定ボタンから\r\nフォルダを指定してください。",
            );
        }
        Err(error) => {
            set(ID_FOLDER, "");
            set(
                ID_TOTAL,
                &format!("集計できませんでした: {}", error_text(&error)),
            );
        }
    }
}

fn total_text(summary: &FolderScanSummary) -> String {
    if summary.warning_count > 0 {
        return format!(
            "読取失敗 {} 件 / 集計分: {} 枚 ({}) / {} フォルダ",
            format_count(summary.warning_count),
            format_count(summary.total_files),
            format_bytes(summary.total_bytes),
            format_count(summary.folders.len())
        );
    }
    if summary.total_files == 0 {
        return "未圧縮の PNG ファイルはありません".into();
    }
    format!(
        "合計: {} 枚 ({}) / {} フォルダ",
        format_count(summary.total_files),
        format_bytes(summary.total_bytes),
        format_count(summary.folders.len())
    )
}

/// 1 行が `columns` 桁に収まるように、フォルダ名の列の幅を調整して整形する。
fn format_rows(folders: &[FolderSummary], columns: usize) -> String {
    let longest = folders
        .iter()
        .map(|folder| display_width(folder_name(folder)))
        .max()
        .unwrap_or(0);
    let numbers = COUNT_COLUMNS + display_width(COUNT_UNIT) + SIZE_COLUMNS;
    let path_columns = longest
        .max(PATH_COLUMNS)
        .min(columns.saturating_sub(numbers))
        .max(MIN_PATH_COLUMNS);
    let rows: Vec<String> = folders
        .iter()
        .map(|folder| format_row(folder, path_columns))
        .collect();
    rows.join("\r\n")
}

fn format_row(folder: &FolderSummary, path_columns: usize) -> String {
    let name = shorten_start(folder_name(folder), path_columns);
    let padding = path_columns.saturating_sub(display_width(&name));
    format!(
        "{name}{:padding$}{:>COUNT_COLUMNS$}{COUNT_UNIT}{:>SIZE_COLUMNS$}",
        "",
        format_count(folder.count),
        format_bytes(folder.total_bytes),
    )
}

fn folder_name(folder: &FolderSummary) -> &str {
    if folder.relative_path.is_empty() {
        "(直下)"
    } else {
        &folder.relative_path
    }
}

/// 収まらなければ、フォルダを区別しやすい末尾側を残して先頭を省略する。
fn shorten_start(text: &str, columns: usize) -> String {
    if display_width(text) <= columns {
        return text.to_owned();
    }
    let mut left = columns.saturating_sub(char_width('…'));
    let mut start = text.len();
    for (index, c) in text.char_indices().rev() {
        let width = char_width(c);
        if width > left {
            break;
        }
        left -= width;
        start = index;
    }
    format!("…{}", &text[start..])
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 日本語の等幅フォントでの幅。半角を 1 とする。
fn char_width(c: char) -> usize {
    if c.is_ascii() || ('\u{ff61}'..='\u{ff9f}').contains(&c) {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn folder(relative_path: &str, count: usize, total_bytes: u64) -> FolderSummary {
        FolderSummary {
            relative_path: relative_path.into(),
            count,
            total_bytes,
        }
    }

    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    #[test]
    fn reload_and_destroy_release_the_window_reference_and_timer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.PNG"), b"abc").unwrap();
        let config = AppConfig {
            vrc_dir_override: Some(dir.path().to_owned()),
            ..AppConfig::default()
        };
        super::super::tests::with_hidden_window(|app| {
            let (hwnd, dialog) = create(app.hwnd.get(), config).unwrap();
            assert_eq!(Rc::strong_count(&dialog), 2);
            send(hwnd, WM_COMMAND, ID_RELOAD as usize, 0);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while dialog.folders.borrow().is_empty() {
                assert!(std::time::Instant::now() < until);
                send(hwnd, WM_TIMER, SCAN_TIMER, 0);
                std::thread::yield_now();
            }
            assert_eq!(*dialog.folders.borrow(), [folder("", 1, 3)]);
            // SAFETY: 作成したスレッドから、再集計中に外部要因で破棄される場合を再現する。
            unsafe {
                assert_eq!(KillTimer(hwnd, SCAN_TIMER), 0);
                send(hwnd, WM_COMMAND, ID_RELOAD as usize, 0);
                assert_ne!(DestroyWindow(hwnd), 0);
            }
            assert!(dialog.done.get() && dialog.destroyed.get());
            assert_eq!(Rc::strong_count(&dialog), 1);
        });
    }

    #[test]
    fn row_has_aligned_columns() {
        assert_eq!(
            format_row(&folder("2026-12", 313, (2.24 * GB) as u64), PATH_COLUMNS),
            "2026-12                         313 枚     2.24 GB"
        );
    }

    #[test]
    fn rows_share_the_same_display_width() {
        let folders = [
            folder("2026-12", 1313, (12.24 * GB) as u64),
            folder("プリント\\2026-11", 7, 900),
            folder("", 1, 5_000_000),
        ];
        for columns in [0, 40, 52, 80] {
            let text = format_rows(&folders, columns);
            let rows: Vec<&str> = text.split("\r\n").collect();
            assert_eq!(rows.len(), 3);
            assert!(rows[2].starts_with("(直下) "));
            let width = display_width(rows[0]);
            assert!(rows.iter().all(|row| display_width(row) == width), "{text}");
            assert!(columns < 40 || width <= columns, "{width} > {columns}");
        }
    }

    #[test]
    fn path_column_grows_for_long_names_and_shortens_when_narrow() {
        let long = "2026-12\\とても長い名前のフォルダ\\sub";
        let folders = [folder(long, 1, 1)];
        assert!(format_rows(&folders, 200).starts_with(long));
        let narrow = format_rows(&folders, 40);
        assert!(narrow.starts_with('…') && narrow.contains("\\sub "));
        assert_eq!(shorten_start("abcdef", 6), "abcdef");
        assert_eq!(shorten_start("abcdefg", 6), "…defg");
        assert_eq!(shorten_start("あいう", 5), "…う");
    }

    #[test]
    fn total_describes_the_scan_result() {
        let mut summary = FolderScanSummary {
            root: PathBuf::from(r"C:\VRChat"),
            total_files: 2566,
            total_bytes: (9.92 * GB) as u64,
            warning_count: 0,
            folders: vec![folder("2026-12", 1, 1); 34],
        };
        assert_eq!(
            total_text(&summary),
            "合計: 2,566 枚 (9.92 GB) / 34 フォルダ"
        );
        summary.total_files = 0;
        assert_eq!(total_text(&summary), "未圧縮の PNG ファイルはありません");
        summary.warning_count = 1;
        assert!(total_text(&summary).starts_with("読取失敗 1 件"));
    }
}
