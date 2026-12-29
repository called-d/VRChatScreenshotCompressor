//! Win32 API の薄いラッパーと、DPI に依存するフォントの管理。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    BP_RADIOBUTTON, CloseThemeData, DrawThemeBackground, GetThemePartSize, RBS_CHECKEDNORMAL,
    RBS_CHECKEDPRESSED, RBS_UNCHECKEDNORMAL, RBS_UNCHECKEDPRESSED, TS_DRAW,
};
use windows_sys::Win32::UI::HiDpi::OpenThemeDataForDpi;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

pub const APP_TITLE: &str = "VRChat Screenshot Compressor";

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

/// `0xRRGGBB` を COLORREF (`0x00BBGGRR`) に変換する。
pub const fn rgb(hex: u32) -> COLORREF {
    ((hex & 0xff) << 16) | (hex & 0xff00) | (hex >> 16)
}

pub const fn scale(value: i32, dpi: i32) -> i32 {
    (value * dpi + 48) / 96
}

pub const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

pub fn contains(rc: &RECT, pt: POINT) -> bool {
    pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom
}

pub fn send(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    // SAFETY: 無効な HWND に対しては 0 が返る。lparam のポインタは呼び出し中だけ参照される。
    unsafe { SendMessageW(hwnd, message, wparam, lparam) }
}

pub fn message_box(owner: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    let title = wide(APP_TITLE);
    // SAFETY: どちらの文字列も NUL 終端で、呼び出しが戻るまで生存する。
    unsafe { MessageBoxW(owner, text.as_ptr(), title.as_ptr(), flags) }
}

pub fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    // SAFETY: 文字列は NUL 終端で、コントロール側にコピーされる。
    unsafe { SetWindowTextW(hwnd, text.as_ptr()) };
}

pub fn place(hwnd: HWND, rc: &RECT) {
    // SAFETY: 無効な HWND なら失敗するだけで副作用はない。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rc.left,
            rc.top,
            rc.right - rc.left,
            rc.bottom - rc.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn child(parent: HWND, id: i32) -> HWND {
    // SAFETY: 見つからない場合は NULL が返る。
    unsafe { GetDlgItem(parent, id) }
}

pub fn set_visible(parent: HWND, id: i32, visible: bool) {
    // SAFETY: child が NULL の場合は何も起きない。
    unsafe { ShowWindow(child(parent, id), if visible { SW_SHOW } else { SW_HIDE }) };
}

pub fn set_enabled(parent: HWND, id: i32, enabled: bool) {
    // SAFETY: child が NULL の場合は何も起きない。
    unsafe { EnableWindow(child(parent, id), i32::from(enabled)) };
}

pub fn set_checked(parent: HWND, id: i32, checked: bool) {
    send(child(parent, id), BM_SETCHECK, usize::from(checked), 0);
}

pub fn is_checked(parent: HWND, id: i32) -> bool {
    send(child(parent, id), BM_GETCHECK, 0, 0) == 1
}

pub fn create_child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    ex_style: u32,
    id: i32,
) -> HWND {
    let text = wide(text);
    // SAFETY: parent は作成中または作成済みのウィンドウ。文字列は呼び出しが戻るまで生存する。
    unsafe {
        CreateWindowExW(
            ex_style,
            class,
            text.as_ptr(),
            WS_CHILD | style,
            0,
            0,
            0,
            0,
            parent,
            id as usize as HMENU,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    }
}

pub fn set_combo_items<S: AsRef<str>>(combo: HWND, items: &[S], selected: usize) {
    send(combo, CB_RESETCONTENT, 0, 0);
    for item in items {
        let item = wide(item.as_ref());
        send(combo, CB_ADDSTRING, 0, item.as_ptr() as LPARAM);
    }
    send(combo, CB_SETCURSEL, selected, 0);
}

pub fn combo_selection(combo: HWND) -> Option<usize> {
    usize::try_from(send(combo, CB_GETCURSEL, 0, 0)).ok()
}

pub fn work_area_at(pt: POINT) -> RECT {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
    };
    // SAFETY: MONITOR_DEFAULTTONEAREST は常に有効なモニタを返し、info は cbSize を設定済み。
    unsafe { GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut info) };
    info.rcWork
}

/// ウィンドウ全体が作業領域に収まる左上座標を返す。収まらない大きさなら左上を優先する。
pub fn clamp_position(x: i32, y: i32, width: i32, height: i32, work: &RECT) -> (i32, i32) {
    (
        x.min(work.right - width).max(work.left),
        y.min(work.bottom - height).max(work.top),
    )
}

/// 所有する GDI オブジェクト。破棄時に DeleteObject する。
pub struct GdiObject(HGDIOBJ);

impl GdiObject {
    pub fn brush(color: COLORREF) -> Self {
        // SAFETY: 失敗時の NULL は DeleteObject と SelectObject の双方で無視される。
        Self(unsafe { CreateSolidBrush(color) })
    }

    pub fn pen(color: COLORREF, width: i32) -> Self {
        // SAFETY: brush と同じ。
        Self(unsafe { CreatePen(PS_SOLID, width, color) })
    }

    pub fn raw(&self) -> HGDIOBJ {
        self.0
    }
}

impl Drop for GdiObject {
    fn drop(&mut self) {
        // SAFETY: このオブジェクトだけが所有しており、DC への選択は使用箇所で解除済み。
        unsafe { DeleteObject(self.0) };
    }
}

pub struct Fonts {
    pub normal: GdiObject,
    pub bold: GdiObject,
    pub title: GdiObject,
    pub symbol: GdiObject,
    /// 丸で囲んだ `?` と `i`。
    pub badge: GdiObject,
}

impl Fonts {
    pub fn new(dpi: i32) -> Self {
        let face = ui_font_face();
        Self {
            normal: create_font(face, 9, FW_NORMAL as i32, dpi),
            bold: create_font(face, 10, FW_BOLD as i32, dpi),
            title: create_font(face, 14, FW_BOLD as i32, dpi),
            symbol: create_font(w!("Segoe UI Symbol"), 11, FW_NORMAL as i32, dpi),
            badge: create_font(face, 8, FW_BOLD as i32, dpi),
        }
    }
}

fn create_font(face: PCWSTR, points: i32, weight: i32, dpi: i32) -> GdiObject {
    create_font_px(face, (points * dpi + 36) / 72, weight)
}

fn create_font_px(face: PCWSTR, height: i32, weight: i32) -> GdiObject {
    // SAFETY: face は静的な NUL 終端文字列。
    GdiObject(unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            0,
            face,
        )
    })
}

/// Yu Gothic UI がインストールされていない環境では Meiryo UI を使う。
fn ui_font_face() -> PCWSTR {
    let face = w!("Yu Gothic UI");
    if is_font_installed(face, &["Yu Gothic UI", "游ゴシック UI"]) {
        face
    } else {
        w!("Meiryo UI")
    }
}

/// 全角が半角のちょうど 2 倍の幅になる等幅フォントと、その半角 1 文字の幅。
pub fn mono_font(dpi: i32) -> (GdiObject, i32) {
    let mut face = w!("BIZ UDGothic");
    if !is_font_installed(face, &["BIZ UDGothic", "BIZ UDゴシック"]) {
        face = w!("MS Gothic");
    }
    // 高さが奇数だと、半角の幅が丸められて全角と桁が揃わない。
    let half = (10 * dpi + 72) / 144;
    (create_font_px(face, half * 2, FW_NORMAL as i32), half)
}

/// `names` は、表示言語によって変わる実際のフォント名の候補。
fn is_font_installed(face: PCWSTR, names: &[&str]) -> bool {
    let font = create_font(face, 9, FW_NORMAL as i32, 96);
    let mut actual = [0u16; 64];
    // SAFETY: メモリ DC はこの中で破棄し、フォントの選択もその前に解除する。
    let len = unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let old = SelectObject(dc, font.raw());
        let len = GetTextFaceW(dc, actual.len() as i32, actual.as_mut_ptr());
        SelectObject(dc, old);
        DeleteDC(dc);
        len
    };
    let actual = String::from_utf16_lossy(&actual[..(len.max(1) - 1) as usize]);
    names.contains(&actual.as_str())
}

/// メモリ DC に描画してから一度に転送する。`area` は `target` 上の座標。
pub fn paint_buffered(target: HDC, area: &RECT, draw: impl FnOnce(&Canvas)) {
    let (width, height) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 {
        return;
    }
    // SAFETY: ここで作成した DC とビットマップは、選択を戻してからこの中で破棄する。
    unsafe {
        let dc = CreateCompatibleDC(target);
        let bitmap = CreateCompatibleBitmap(target, width, height);
        let old = SelectObject(dc, bitmap);
        SetViewportOrgEx(dc, -area.left, -area.top, std::ptr::null_mut());
        SetBkMode(dc, TRANSPARENT as i32);
        draw(&Canvas { dc });
        SetViewportOrgEx(dc, 0, 0, std::ptr::null_mut());
        BitBlt(
            target, area.left, area.top, width, height, dc, 0, 0, SRCCOPY,
        );
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
    }
}

pub struct Canvas {
    dc: HDC,
}

impl Canvas {
    pub fn fill(&self, rc: &RECT, color: COLORREF) {
        let brush = GdiObject::brush(color);
        // SAFETY: dc は paint_buffered の間だけ有効で、Canvas はその外に出ない。
        unsafe { FillRect(self.dc, rc, brush.raw()) };
    }

    pub fn round_rect(
        &self,
        rc: &RECT,
        fill: COLORREF,
        border: COLORREF,
        border_width: i32,
        radius: i32,
    ) {
        let brush = GdiObject::brush(fill);
        let pen = GdiObject::pen(border, border_width);
        let inset = border_width / 2;
        // SAFETY: fill と同じ。ペンとブラシは破棄前に選択を解除する。
        unsafe {
            let old_brush = SelectObject(self.dc, brush.raw());
            let old_pen = SelectObject(self.dc, pen.raw());
            RoundRect(
                self.dc,
                rc.left + inset,
                rc.top + inset,
                rc.right - inset,
                rc.bottom - inset,
                radius * 2,
                radius * 2,
            );
            SelectObject(self.dc, old_pen);
            SelectObject(self.dc, old_brush);
        }
    }

    pub fn text(
        &self,
        text: &str,
        font: &GdiObject,
        color: COLORREF,
        rc: &RECT,
        align: DRAW_TEXT_FORMAT,
    ) {
        // 空の Vec のポインタは無効なアドレスで、DrawTextW は長さ 0 でも参照することがある。
        if text.is_empty() {
            return;
        }
        let text: Vec<u16> = text.encode_utf16().collect();
        let mut rc = *rc;
        // SAFETY: 文字数を渡すので NUL 終端は不要。フォントは描画後に選択を解除する。
        unsafe {
            let old = SelectObject(self.dc, font.raw());
            SetTextColor(self.dc, color);
            DrawTextW(
                self.dc,
                text.as_ptr(),
                text.len() as i32,
                &mut rc,
                align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SelectObject(self.dc, old);
        }
    }

    /// システムのテーマのラジオボタンの丸を `rc` の左端に描画し、丸の右端の座標を返す。
    pub fn radio_mark(&self, rc: &RECT, checked: bool, pressed: bool, dark: bool, dpi: i32) -> i32 {
        let class = if dark {
            w!("DarkMode_Explorer::Button")
        } else {
            w!("Button")
        };
        let state = match (checked, pressed) {
            (false, false) => RBS_UNCHECKEDNORMAL,
            (false, true) => RBS_UNCHECKEDPRESSED,
            (true, false) => RBS_CHECKEDNORMAL,
            (true, true) => RBS_CHECKEDPRESSED,
        };
        let side = scale(13, dpi);
        let mut size = SIZE::default();
        // SAFETY: fill と同じ。テーマのハンドルはこの中で閉じる。
        unsafe {
            let theme = OpenThemeDataForDpi(std::ptr::null_mut(), class, dpi as u32);
            if theme == 0
                || GetThemePartSize(
                    theme,
                    self.dc,
                    BP_RADIOBUTTON,
                    state,
                    std::ptr::null(),
                    TS_DRAW,
                    &mut size,
                ) < 0
                || size.cx <= 0
                || size.cy <= 0
            {
                size = SIZE { cx: side, cy: side };
            }
            let top = (rc.top + rc.bottom - size.cy) / 2;
            let mut mark = rect(rc.left, top, rc.left + size.cx, top + size.cy);
            let drawn = theme != 0
                && DrawThemeBackground(
                    theme,
                    self.dc,
                    BP_RADIOBUTTON,
                    state,
                    &mark,
                    std::ptr::null(),
                ) >= 0;
            if theme != 0 {
                CloseThemeData(theme);
            }
            if !drawn {
                let checked = if checked { DFCS_CHECKED } else { 0 };
                DrawFrameControl(self.dc, &mut mark, DFC_BUTTON, DFCS_BUTTONRADIO | checked);
            }
            mark.right
        }
    }

    pub fn circle_text(
        &self,
        rc: &RECT,
        diameter: i32,
        border_width: i32,
        color: COLORREF,
        text: &str,
        font: &GdiObject,
    ) {
        let cx = (rc.left + rc.right) / 2;
        let cy = (rc.top + rc.bottom) / 2;
        let left = cx - diameter / 2;
        let top = cy - diameter / 2;
        let circle = rect(left, top, left + diameter, top + diameter);
        let pen = GdiObject::pen(color, border_width);
        // SAFETY: fill と同じ。ストックブラシは破棄不要で、ペンとブラシは描画後に選択解除する。
        unsafe {
            let old_brush = SelectObject(self.dc, GetStockObject(HOLLOW_BRUSH));
            let old_pen = SelectObject(self.dc, pen.raw());
            Ellipse(
                self.dc,
                circle.left,
                circle.top,
                circle.right,
                circle.bottom,
            );
            SelectObject(self.dc, old_pen);
            SelectObject(self.dc, old_brush);
        }
        self.text(text, font, color, &circle, DT_CENTER);
    }

    pub fn focus_rect(&self, rc: &RECT) {
        // SAFETY: fill と同じ。
        unsafe {
            SetTextColor(self.dc, 0);
            DrawFocusRect(self.dc, rc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_width_text_is_twice_as_wide_in_the_mono_font() {
        for dpi in [96, 120, 144, 168, 192] {
            let (font, half) = mono_font(dpi);
            let width = |text: &str| {
                let text: Vec<u16> = text.encode_utf16().collect();
                let mut size = SIZE::default();
                // SAFETY: メモリ DC はこの中で破棄し、フォントの選択もその前に解除する。
                unsafe {
                    let dc = CreateCompatibleDC(std::ptr::null_mut());
                    let old = SelectObject(dc, font.raw());
                    GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
                    SelectObject(dc, old);
                    DeleteDC(dc);
                }
                size.cx
            };
            assert_eq!(width("2026-12"), half * 7, "{dpi}");
            assert_eq!(width("直下…枚"), half * 8, "{dpi}");
        }
    }

    #[test]
    fn scaling_rounds_to_nearest_pixel() {
        assert_eq!(scale(440, 96), 440);
        assert_eq!(scale(13, 120), 16);
        assert_eq!(scale(13, 144), 20);
        assert_eq!(scale(500, 192), 1000);
    }

    #[test]
    fn colors_are_converted_to_colorref_order() {
        assert_eq!(rgb(0x3A7BD5), 0x00D5_7B3A);
    }

    #[test]
    fn position_is_clamped_into_work_area() {
        let work = rect(-1920, 0, 0, 1040);
        assert_eq!(clamp_position(-500, 100, 440, 500, &work), (-500, 100));
        assert_eq!(clamp_position(500, 2000, 440, 500, &work), (-440, 540));
        assert_eq!(clamp_position(-9000, -50, 440, 500, &work), (-1920, 0));
        assert_eq!(clamp_position(-100, 10, 440, 2000, &work), (-440, 0));
    }
}
