//! システムのライト／ダークモードの検出と、配色・Win32 コントロールへの適用。

use super::win::{GdiObject, rgb, send};
use std::cell::Cell;
use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::{COLORREF, ERROR_SUCCESS, HWND, LRESULT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    HDC, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, SetBkColor,
    SetTextColor,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::Controls::{SetWindowTheme, TTM_SETTIPBKCOLOR, TTM_SETTIPTEXTCOLOR};
use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
use windows_sys::core::{PCSTR, w};

/// Windows 10 1903 / 1909 での `DWMWA_USE_IMMERSIVE_DARK_MODE` の値。
const DWMWA_USE_IMMERSIVE_DARK_MODE_1903: u32 = 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
}

impl ThemeMode {
    pub fn detect() -> Self {
        Self::from_system_values(apps_use_light_theme(), high_contrast_enabled())
    }

    /// ハイコントラストではユーザーが選んだ配色を優先し、独自のダーク配色を使わない。
    fn from_system_values(apps_use_light_theme: Option<u32>, high_contrast: bool) -> Self {
        if !high_contrast && apps_use_light_theme == Some(0) {
            Self::Dark
        } else {
            Self::Light
        }
    }

    pub fn is_dark(self) -> bool {
        self == Self::Dark
    }
}

fn apps_use_light_theme() -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: value と size はローカル変数で、書き込まれるのは size で指定した 4 バイトまで。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    (status == ERROR_SUCCESS && size == size_of::<u32>() as u32).then_some(value)
}

fn high_contrast_enabled() -> bool {
    let mut info = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize と uiParam に書き込み先の構造体のサイズを指定している。
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, info.cbSize, (&raw mut info).cast(), 0)
    } != 0;
    ok && info.dwFlags & HCF_HIGHCONTRASTON != 0
}

#[derive(Debug, PartialEq, Eq)]
pub struct ZoneStyle {
    pub bg: COLORREF,
    pub border: COLORREF,
    pub hot_bg: COLORREF,
    pub hot_border: COLORREF,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Palette {
    pub window_bg: COLORREF,
    pub surface_bg: COLORREF,
    pub surface_pressed: COLORREF,
    pub control_border: COLORREF,
    pub text: COLORREF,
    pub subtext: COLORREF,
    pub disabled_text: COLORREF,
    pub line: COLORREF,
    pub accent: COLORREF,
    pub accent_light: COLORREF,
    pub progress_track: COLORREF,
    pub lossless: ZoneStyle,
    pub lossy: ZoneStyle,
    pub restore: ZoneStyle,
    pub tooltip_bg: COLORREF,
    pub tooltip_text: COLORREF,
}

impl Palette {
    const LIGHT: Self = Self {
        window_bg: rgb(0xFFFFFF),
        surface_bg: rgb(0xFFFFFF),
        surface_pressed: rgb(0xD8E3EE),
        control_border: rgb(0xB4BEC8),
        text: rgb(0x1F2933),
        subtext: rgb(0x5B6770),
        disabled_text: rgb(0x868F98),
        line: rgb(0xD5DCE3),
        accent: rgb(0x3A7BD5),
        accent_light: rgb(0xE6F0FA),
        progress_track: rgb(0xE3E8EE),
        lossless: ZoneStyle {
            bg: rgb(0xF3F6FA),
            border: rgb(0x6B8CAE),
            hot_bg: rgb(0xE6F0FA),
            hot_border: rgb(0x3A7BD5),
        },
        lossy: ZoneStyle {
            bg: rgb(0xFDF3F3),
            border: rgb(0xD48A8A),
            hot_bg: rgb(0xFBE4E4),
            hot_border: rgb(0xC94A4A),
        },
        restore: ZoneStyle {
            bg: rgb(0xF4F8F5),
            border: rgb(0x6E9E7E),
            hot_bg: rgb(0xE2F1E7),
            hot_border: rgb(0x3B8A57),
        },
        tooltip_bg: rgb(0xFFFFFF),
        tooltip_text: rgb(0x1F2933),
    };

    const DARK: Self = Self {
        window_bg: rgb(0x1F1F1F),
        surface_bg: rgb(0x2B2B2B),
        surface_pressed: rgb(0x3A3D42),
        control_border: rgb(0x4E545C),
        text: rgb(0xF0F2F5),
        subtext: rgb(0xA6B0BA),
        disabled_text: rgb(0x6E7681),
        line: rgb(0x383C42),
        accent: rgb(0x5EA0F0),
        accent_light: rgb(0x243B55),
        progress_track: rgb(0x32363C),
        lossless: ZoneStyle {
            bg: rgb(0x232B35),
            border: rgb(0x4F7299),
            hot_bg: rgb(0x283D56),
            hot_border: rgb(0x66A8F5),
        },
        lossy: ZoneStyle {
            bg: rgb(0x352326),
            border: rgb(0xA65B60),
            hot_bg: rgb(0x4A272C),
            hot_border: rgb(0xE5737B),
        },
        restore: ZoneStyle {
            bg: rgb(0x212E26),
            border: rgb(0x4F8060),
            hot_bg: rgb(0x274131),
            hot_border: rgb(0x62BD80),
        },
        tooltip_bg: rgb(0x2B2B2B),
        tooltip_text: rgb(0xF0F2F5),
    };

    pub fn for_mode(mode: ThemeMode) -> &'static Self {
        match mode {
            ThemeMode::Light => &Self::LIGHT,
            ThemeMode::Dark => &Self::DARK,
        }
    }
}

/// WM_CTLCOLOR* の呼び出し元がブラシを使い終える前にテーマ変更が
/// 再入してもよいように、どちらのブラシもウィンドウ破棄まで保持する。
pub struct WindowTheme {
    mode: Cell<ThemeMode>,
    light: Theme,
    dark: Theme,
}

impl WindowTheme {
    pub fn new() -> Self {
        Self {
            mode: Cell::new(ThemeMode::detect()),
            light: Theme::new(ThemeMode::Light),
            dark: Theme::new(ThemeMode::Dark),
        }
    }

    pub fn current(&self) -> &Theme {
        match self.mode.get() {
            ThemeMode::Light => &self.light,
            ThemeMode::Dark => &self.dark,
        }
    }

    pub fn refresh(&self) -> bool {
        let mode = ThemeMode::detect();
        self.mode.replace(mode) != mode
    }
}

pub struct Theme {
    pub mode: ThemeMode,
    pub palette: &'static Palette,
    pub window_brush: GdiObject,
    surface_brush: GdiObject,
}

impl Theme {
    fn new(mode: ThemeMode) -> Self {
        let palette = Palette::for_mode(mode);
        Self {
            mode,
            palette,
            window_brush: GdiObject::brush(palette.window_bg),
            surface_brush: GdiObject::brush(palette.surface_bg),
        }
    }

    /// ウィンドウの背景に直接置かれたコントロールの色を設定し、背景ブラシを返す。
    pub fn window_colors(&self, dc: HDC) -> LRESULT {
        set_colors(dc, self.palette.text, self.palette.window_bg);
        self.window_brush.raw() as LRESULT
    }

    /// エディットやリストの色を設定し、背景ブラシを返す。
    pub fn surface_colors(&self, dc: HDC) -> LRESULT {
        set_colors(dc, self.palette.text, self.palette.surface_bg);
        self.surface_brush.raw() as LRESULT
    }
}

fn set_colors(dc: HDC, text: COLORREF, background: COLORREF) {
    // SAFETY: 無効な DC なら失敗するだけで副作用はない。
    unsafe {
        SetTextColor(dc, text);
        SetBkColor(dc, background);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AppModeApi {
    AllowDarkModeForApp,
    SetPreferredAppMode,
}

fn app_mode_api(major: u32, minor: u32, build: u32) -> Option<AppModeApi> {
    match (major, minor, build) {
        (10, 0, 17763) => Some(AppModeApi::AllowDarkModeForApp),
        (10, 0, 18362..) => Some(AppModeApi::SetPreferredAppMode),
        _ => None,
    }
}

/// メニューなど、システムが描画する部品のダーク表示を許可する。ウィンドウを作成する前に呼ぶ。
pub fn init_process_dark_mode() {
    const APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;
    const ALLOW_DARK: i32 = 1;
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: version は初期化済みで、サイズを指定した書き込み先。
    if unsafe { RtlGetVersion(&mut version) } != 0 {
        return;
    }
    let Some(api) = app_mode_api(
        version.dwMajorVersion,
        version.dwMinorVersion,
        version.dwBuildNumber,
    ) else {
        return;
    };

    // SAFETY: SetWindowTheme を静的にインポートするので DLL はプロセス終了まで有効。
    // 非公開の序数 135 は 1809 では C++ bool、1903 以降では 32 ビットの列挙型を使う。
    unsafe {
        let uxtheme = GetModuleHandleW(w!("uxtheme.dll"));
        if uxtheme.is_null() {
            return;
        }
        let Some(address) = GetProcAddress(uxtheme, APP_MODE as PCSTR) else {
            return;
        };
        match api {
            AppModeApi::AllowDarkModeForApp => {
                let allow: unsafe extern "system" fn(bool) -> bool = std::mem::transmute(address);
                allow(true);
            }
            AppModeApi::SetPreferredAppMode => {
                let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(address);
                set(ALLOW_DARK);
            }
        }
        if let Some(address) = GetProcAddress(uxtheme, FLUSH_MENU_THEMES as PCSTR) {
            let flush_menu_themes: unsafe extern "system" fn() = std::mem::transmute(address);
            flush_menu_themes();
        }
    }
}

/// タイトルバーの配色を切り替える。
pub fn apply_window_dark_mode(hwnd: HWND, mode: ThemeMode) {
    let enabled = i32::from(mode.is_dark());
    for attribute in [
        DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
        DWMWA_USE_IMMERSIVE_DARK_MODE_1903,
    ] {
        // SAFETY: 属性の値は BOOL で、呼び出し中だけ参照される。未対応の属性ならエラーが返る。
        let result = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&raw const enabled).cast(),
                size_of::<i32>() as u32,
            )
        };
        if result >= 0 {
            break;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    /// コンボボックスとエディット。
    Field,
    PushButton,
    /// チェックボックスとラジオボタン。
    Toggle,
}

pub fn apply_control_theme(control: HWND, kind: ControlKind, mode: ThemeMode) {
    let (app_name, id_list) = match (mode, kind) {
        (ThemeMode::Light, _) => (w!("Explorer"), std::ptr::null()),
        (ThemeMode::Dark, ControlKind::Field) => (w!("DarkMode_CFD"), std::ptr::null()),
        (ThemeMode::Dark, ControlKind::PushButton) => (w!("DarkMode_Explorer"), std::ptr::null()),
        // テーマ付きの描画は WM_CTLCOLORSTATIC の文字色を無視して黒で描く。
        (ThemeMode::Dark, ControlKind::Toggle) => (w!(""), w!("")),
    };
    // SAFETY: 文字列は静的な NUL 終端文字列。無効な HWND ならエラーが返る。
    unsafe { SetWindowTheme(control, app_name, id_list) };
}

pub fn apply_tooltip_theme(tooltip: HWND, mode: ThemeMode) {
    let app_name = match mode {
        ThemeMode::Light => w!("Explorer"),
        ThemeMode::Dark => w!("DarkMode_Explorer"),
    };
    // SAFETY: apply_control_theme と同じ。
    unsafe { SetWindowTheme(tooltip, app_name, std::ptr::null()) };
    let palette = Palette::for_mode(mode);
    send(tooltip, TTM_SETTIPBKCOLOR, palette.tooltip_bg as usize, 0);
    send(
        tooltip,
        TTM_SETTIPTEXTCOLOR,
        palette.tooltip_text as usize,
        0,
    );
}

/// 枠と子コントロールも含めて再描画する。
pub fn redraw_all(hwnd: HWND) {
    // SAFETY: NULL の矩形とリージョンはウィンドウ全体を表す。
    unsafe {
        RedrawWindow(
            hwnd,
            std::ptr::null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_mode_requires_explicit_zero_without_high_contrast() {
        for (value, high_contrast, expected) in [
            (Some(0), false, ThemeMode::Dark),
            (Some(1), false, ThemeMode::Light),
            (None, false, ThemeMode::Light),
            (Some(0), true, ThemeMode::Light),
            (Some(1), true, ThemeMode::Light),
            (None, true, ThemeMode::Light),
        ] {
            assert_eq!(
                ThemeMode::from_system_values(value, high_contrast),
                expected,
                "{value:?}, {high_contrast}"
            );
        }
    }

    #[test]
    fn app_mode_uses_the_abi_for_the_windows_build() {
        for build in [15063, 17134, 17762, 18361] {
            assert_eq!(app_mode_api(10, 0, build), None);
        }
        assert_eq!(
            app_mode_api(10, 0, 17763),
            Some(AppModeApi::AllowDarkModeForApp)
        );
        for build in [18362, 19045, 22000, 26100] {
            assert_eq!(
                app_mode_api(10, 0, build),
                Some(AppModeApi::SetPreferredAppMode)
            );
        }
        assert_eq!(app_mode_api(6, 3, 9600), None);
    }

    #[test]
    fn theme_switches_keep_both_sets_of_brushes_alive() {
        let themes = WindowTheme::new();
        themes.mode.set(ThemeMode::Light);
        let light = themes.current();
        themes.mode.set(ThemeMode::Dark);
        let dark = themes.current();
        assert_ne!(light.window_brush.raw(), dark.window_brush.raw());
        themes.mode.set(ThemeMode::Light);
        assert_eq!(
            themes.current().window_brush.raw(),
            light.window_brush.raw()
        );
        themes.mode.set(ThemeMode::Dark);
        assert_eq!(
            themes.current().surface_brush.raw(),
            dark.surface_brush.raw()
        );
    }

    #[test]
    fn theme_uses_the_palette_of_its_mode() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let theme = Theme::new(mode);
            assert_eq!(theme.mode, mode);
            assert_eq!(theme.palette, Palette::for_mode(mode));
            assert!(!theme.window_brush.raw().is_null());
            assert!(!theme.surface_brush.raw().is_null());
        }
        assert_eq!(Palette::for_mode(ThemeMode::Light).window_bg, rgb(0xFFFFFF));
        assert_eq!(Palette::for_mode(ThemeMode::Dark).window_bg, rgb(0x1F1F1F));
    }

    /// WCAG 2 のコントラスト比。
    fn contrast(a: COLORREF, b: COLORREF) -> f64 {
        let luminance = |color: COLORREF| {
            let channel = |shift: u32| {
                let value = f64::from(color >> shift & 0xff) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_is_readable_on_every_background() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = Palette::for_mode(mode);
            let mut pairs = vec![
                ("text/window", p.text, p.window_bg, 4.5),
                ("text/surface", p.text, p.surface_bg, 4.5),
                ("text/pressed", p.text, p.surface_pressed, 4.5),
                ("subtext/window", p.subtext, p.window_bg, 4.5),
                ("subtext/surface", p.subtext, p.surface_bg, 4.5),
                ("disabled/window", p.disabled_text, p.window_bg, 3.0),
                ("accent/window", p.accent, p.window_bg, 3.0),
                ("accent/accent_light", p.accent, p.accent_light, 3.0),
                ("tooltip", p.tooltip_text, p.tooltip_bg, 4.5),
            ];
            for zone in [&p.lossless, &p.lossy, &p.restore] {
                pairs.push(("text/zone", p.text, zone.bg, 4.5));
                pairs.push(("subtext/zone", p.subtext, zone.bg, 4.5));
                pairs.push(("hot text/zone", zone.hot_border, zone.hot_bg, 3.0));
                pairs.push(("busy text/zone", zone.hot_border, zone.bg, 3.0));
            }
            for (name, foreground, background, minimum) in pairs {
                let ratio = contrast(foreground, background);
                assert!(ratio >= minimum, "{mode:?} {name}: {ratio:.2}");
            }
        }
    }
}
