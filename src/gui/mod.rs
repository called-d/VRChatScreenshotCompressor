//! Win32 と GDI だけで描画するドロップパッド。

mod drop_target;
mod layout;
mod licenses;
mod settings;
mod summary;
mod theme;
mod win;
mod worker;

use crate::cli::{format_bytes, format_count};
use crate::config::{self, ConfigStatus};
use crate::pipeline;
use crate::types::{
    AppConfig, AppError, AppResult, BatchSummary, CancelFlag, CompressOptions, CompressionMode,
    DragFileCounts, OriginalFileAction, OutputFormat, RestoreOptions, ScanResult,
};
use drop_target::{DropHandler, DropTargetRef};
use layout::{CLIENT_HEIGHT, CLIENT_WIDTH, DropZone, HitTarget, Layout, Tab};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use theme::{ControlKind, WindowTheme};
use win::*;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, DT_CENTER, DT_LEFT, EndPaint, FillRect, HDC, InvalidateRect, PAINTSTRUCT,
    ScreenToClient, UpdateWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::{
    OleInitialize, OleUninitialize, RegisterDragDrop, RevokeDragDrop,
};
use windows_sys::Win32::System::SystemServices::{SS_NOTIFY, SS_OWNERDRAW};
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, CDDS_PREPAINT, CDIS_DISABLED, CDRF_SKIPDEFAULT, DRAWITEMSTRUCT,
    ICC_STANDARD_CLASSES, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
    NM_CUSTOMDRAW, NMCUSTOMDRAW, NMHDR, ODS_DISABLED, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED,
    TOOLTIPS_CLASSW, TTDT_AUTOPOP, TTDT_INITIAL, TTF_IDISHWND, TTF_SUBCLASS, TTM_ADDTOOLW,
    TTM_SETDELAYTIME, TTM_SETMAXTIPWIDTH, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW, WC_BUTTONW,
    WC_COMBOBOXW, WC_STATICW,
};
use windows_sys::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, IsWindowEnabled, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

const CLASS_NAME: PCWSTR = w!("VRChatScreenshotCompressorMain");
const STYLE: u32 =
    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_THICKFRAME | WS_CLIPCHILDREN;
const EX_STYLE: u32 = WS_EX_CONTROLPARENT;
/// これより小さくすると、ドロップゾーンの文字が収まらない。
const MIN_CLIENT_HEIGHT: i32 = 430;

/// `App::dropped` に値があることだけを伝える。wparam と lparam は使わない。
const WM_DROPPED: u32 = WM_APP + 2;
const WM_INITIAL_PATHS: u32 = WM_APP + 3;

const HOVER_TIMER: usize = 1;
const HOVER_POLL_MS: u32 = 50;
const HOVER_SWITCH: Duration = Duration::from_millis(300);
/// 処理中のアニメーションを進める。`WM_WORKER` が届かなくても完了を検知できるように、通知も確認する。
const WORKER_TIMER: usize = 2;
const WORKER_TICK_MS: u32 = 50;
/// 進行中を示すバーが端から端まで流れるのにかかるタイマーの回数。
const MARQUEE_TICKS: u32 = 32;

const ID_TAB_COMPRESS: i32 = 100;
const ID_TAB_RESTORE: i32 = 101;
const ID_TOPMOST: i32 = 102;
const ID_WEBP: i32 = 110;
const ID_JXL: i32 = 111;
const ID_COMPRESS_ALL: i32 = 112;
const ID_INFO: i32 = 113;
const ID_QUALITY: i32 = 114;
const ID_FORMAT_HELP: i32 = 115;
const ID_ORIGINAL: i32 = 120;
const ID_METADATA: i32 = 121;
const ID_CANCEL_JOB: i32 = 130;
const ID_SETTINGS: i32 = 131;

const COMPRESS_CONTROLS: [i32; 6] = [
    ID_WEBP,
    ID_JXL,
    ID_FORMAT_HELP,
    ID_COMPRESS_ALL,
    ID_INFO,
    ID_QUALITY,
];
const RESTORE_CONTROLS: [i32; 2] = [ID_ORIGINAL, ID_METADATA];

const COMPRESS_ALL_HELP: &str = "VRChat のスクリーンショットフォルダの未圧縮の png ファイルを全て可逆圧縮します\n（クリックでフォルダ別の未処理件数を表示）";
const FORMAT_HELP: &str = "\
出力形式の違い（VRChat スクリーンショット実測目安）

■ WebP（標準・おすすめ）
・可逆圧縮: 約 38% 削減（画質劣化なし）
・非可逆圧縮 (q=85): 約 93% 削減・高速
・エクスプローラや Discord・ブラウザ等でそのまま表示可能

■ JPEG XL (.jxl)
・可逆圧縮: 約 45% 削減（WebP 可逆よりさらに約 11% 小容量）
・非可逆圧縮 (d=1.0): 約 88% 削減・高画質寄り
・エクスプローラのサムネイル表示には Microsoft Store の
  「JPEG XL Image Extension」（Windows 11 24H2 以降）が必要
・SNS 等へ貼る際は「PNG に戻す」で変換して利用";
const READY_STATUS: &str = "ファイルやフォルダをドロップしてください";

struct DropRequest {
    zone: DropZone,
    paths: Vec<PathBuf>,
}

/// ドラッグ中の項目に含まれる画像の集計状況。
#[derive(Clone, Copy)]
enum DragCount {
    Counting,
    Counted(DragFileCounts),
    Failed,
}

struct Drag {
    count: DragCount,
    target: Option<HitTarget>,
    hover: HoverSwitch,
}

/// ドラッグしたまま非アクティブなタブに留まった時間を測る。
struct HoverSwitch {
    tab: Option<Tab>,
    since: Instant,
}

impl HoverSwitch {
    fn new(now: Instant) -> Self {
        Self {
            tab: None,
            since: now,
        }
    }

    /// 切り替えるべきタブがあれば返す。
    fn update(&mut self, target: Option<HitTarget>, active: Tab, now: Instant) -> Option<Tab> {
        let hovered = match target {
            Some(HitTarget::Tab(tab)) if tab != active => Some(tab),
            _ => None,
        };
        if hovered != self.tab {
            self.tab = hovered;
            self.since = now;
        }
        hovered.filter(|_| now.duration_since(self.since) >= HOVER_SWITCH)
    }
}

struct Job {
    cancel: CancelFlag,
    mailbox: Arc<worker::Mailbox>,
    active_zone: DropZone,
    /// 進行中のゾーンに表示する文言。処理中に設定が変わっても、開始時の内容を表示し続ける。
    activity: String,
}

struct App {
    hwnd: Cell<HWND>,
    dpi: Cell<i32>,
    fonts: RefCell<Fonts>,
    theme: WindowTheme,
    config: RefCell<AppConfig>,
    /// 真の間は、ユーザーが設定を変更するまで設定ファイルに書き込まない。
    protect_config_file: Cell<bool>,
    custom_quality: Cell<CustomQuality>,
    tab: Cell<Tab>,
    drag: RefCell<Option<Drag>>,
    drag_count: worker::Query<DragFileCounts>,
    job: RefCell<Option<Job>>,
    /// ドロップされてから処理を始めるまでの間だけ値が入る。
    dropped: Mutex<Option<DropRequest>>,
    progress: RefCell<worker::Progress>,
    anim_tick: Cell<u32>,
    status: RefCell<String>,
    position: Cell<Option<(i32, i32)>>,
    closing: Cell<bool>,
    /// 終了確認のメッセージボックスを表示している間だけ真になる。
    confirming_close: Cell<bool>,
    /// 未圧縮 PNG の要約を表示している間だけ真になる。
    showing_summary: Cell<bool>,
    initial_paths: RefCell<Vec<PathBuf>>,
    drop_target: RefCell<Option<DropTargetRef>>,
    tooltip: Cell<HWND>,
}

/// GUI を起動し、ウィンドウが閉じられるまで戻らない。
pub fn run_gui(initial_paths: Vec<PathBuf>) {
    // SAFETY: OLE の初期化と終了は同じスレッドで対にして呼ぶ。App はメッセージループの終了まで生存する。
    unsafe {
        // マニフェストで設定済みの場合は失敗するが、同じ設定なので問題ない。
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let ole = OleInitialize(std::ptr::null());
        let controls = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES | ICC_WIN95_CLASSES,
        };
        InitCommonControlsEx(&controls);
        theme::init_process_dark_mode();

        let (config, config_status) = config::load_config_with_status();
        let app = Box::new(App::new(config, config_status, initial_paths));
        if create_window(&app) {
            let hwnd = app.hwnd.get();
            ShowWindow(hwnd, SW_SHOWNORMAL);
            UpdateWindow(hwnd);
            if !app.initial_paths.borrow().is_empty() {
                PostMessageW(hwnd, WM_INITIAL_PATHS, 0, 0);
            }
            message_loop(hwnd);
            // GetMessageW がエラーを返した場合は、ウィンドウが App を参照したまま残っている。
            if IsWindow(hwnd) != 0 {
                DestroyWindow(hwnd);
            }
        } else {
            message_box(
                std::ptr::null_mut(),
                "ウィンドウを作成できませんでした。",
                MB_OK | MB_ICONERROR,
            );
        }
        drop(app);
        if ole >= 0 {
            OleUninitialize();
        }
    }
}

unsafe fn message_loop(hwnd: HWND) {
    // SAFETY: msg は GetMessageW が書き込む領域。
    unsafe {
        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe fn create_window(app: &App) -> bool {
    // SAFETY: app は run_gui の終了まで生存し、ウィンドウはそれより先に破棄される。
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        // リソースに ID 1 のアイコンがなければ既定のアイコンを使う。
        let mut icon = LoadIconW(instance, 1 as PCWSTR);
        if icon.is_null() {
            icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: CLASS_NAME,
            ..std::mem::zeroed()
        };
        RegisterClassExW(&class);

        let saved = app.position.get();
        let (x, y) = saved.unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT));
        let title = wide(APP_TITLE);
        let hwnd = CreateWindowExW(
            EX_STYLE,
            CLASS_NAME,
            title.as_ptr(),
            STYLE,
            x,
            y,
            CLIENT_WIDTH,
            CLIENT_HEIGHT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            (&raw const *app).cast(),
        );
        if hwnd.is_null() {
            return false;
        }

        let mut current = RECT::default();
        GetWindowRect(hwnd, &mut current);
        let (x, y) = saved.unwrap_or((current.left, current.top));
        let (width, height) = window_size(CLIENT_WIDTH, CLIENT_HEIGHT, app.dpi.get());
        let work = work_area_at(POINT {
            x: x + width / 2,
            y: y + scale(16, app.dpi.get()),
        });
        let height = height.min(work.bottom - work.top);
        let (x, y) = clamp_position(x, y, width, height, &work);
        place(hwnd, &rect(x, y, x + width, y + height));

        app.apply_topmost();
        true
    }
}

/// 論理サイズのクライアント領域を持つウィンドウの、物理ピクセルでの外形サイズ。
fn window_size(client_width: i32, client_height: i32, dpi: i32) -> (i32, i32) {
    let mut rc = rect(0, 0, scale(client_width, dpi), scale(client_height, dpi));
    // SAFETY: rc はローカル変数。
    unsafe { AdjustWindowRectExForDpi(&mut rc, STYLE, 0, EX_STYLE, dpi as u32) };
    (rc.right - rc.left, rc.bottom - rc.top)
}

fn app_from<'a>(hwnd: HWND) -> Option<&'a App> {
    // SAFETY: USERDATA は WM_NCCREATE から WM_NCDESTROY の間だけ App を指し、App はその間生存する。
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const App).as_ref() }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: lparam の解釈は各メッセージの仕様に従う。独自メッセージの lparam は使わない。
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let Some(app) = app_from(hwnd) else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_CREATE => {
                app.on_create(hwnd);
                0
            }
            WM_SIZE => {
                app.arrange();
                0
            }
            WM_MOVE => {
                if IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 {
                    let mut rc = RECT::default();
                    GetWindowRect(hwnd, &mut rc);
                    app.position.set(Some((rc.left, rc.top)));
                }
                0
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam as *mut MINMAXINFO);
                let (width, height) = window_size(CLIENT_WIDTH, MIN_CLIENT_HEIGHT, app.dpi.get());
                info.ptMinTrackSize = POINT {
                    x: width,
                    y: height,
                };
                0
            }
            WM_DPICHANGED => {
                app.dpi.set((wparam & 0xffff) as i32);
                app.apply_fonts();
                place(hwnd, &*(lparam as *const RECT));
                app.arrange();
                0
            }
            WM_ERASEBKGND => {
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                FillRect(
                    wparam as HDC,
                    &client,
                    app.theme.current().window_brush.raw(),
                );
                1
            }
            WM_PAINT => {
                let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
                let dc = BeginPaint(hwnd, &mut ps);
                app.paint(dc, &ps.rcPaint);
                EndPaint(hwnd, &ps);
                0
            }
            // BS_OWNERDRAW では選択状態やグループ内の移動を Windows が管理できない。
            WM_NOTIFY if matches!(wparam as i32, ID_WEBP | ID_JXL) && lparam != 0 => {
                let header = &*(lparam as *const NMHDR);
                if header.code == NM_CUSTOMDRAW && header.hwndFrom == child(hwnd, wparam as i32) {
                    let draw = &*(lparam as *const NMCUSTOMDRAW);
                    if draw.dwDrawStage == CDDS_PREPAINT {
                        app.draw_radio(wparam as i32, draw);
                        return CDRF_SKIPDEFAULT as LRESULT;
                    }
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_DRAWITEM => {
                app.draw_button(&*(lparam as *const DRAWITEMSTRUCT));
                1
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => app.theme.current().window_colors(wparam as HDC),
            WM_CTLCOLORLISTBOX | WM_CTLCOLOREDIT if app.theme.current().mode.is_dark() => {
                app.theme.current().surface_colors(wparam as HDC)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                if app.theme.refresh() {
                    app.apply_theme();
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_COMMAND => {
                app.on_command((wparam & 0xffff) as i32, (wparam >> 16) as u32);
                0
            }
            WM_TIMER if wparam == HOVER_TIMER => {
                app.check_hover();
                app.receive_drag_count();
                0
            }
            WM_TIMER if wparam == WORKER_TIMER => {
                app.animate();
                app.receive_worker();
                0
            }
            worker::WM_WORKER => {
                app.receive_worker();
                0
            }
            WM_DROPPED => {
                app.start_dropped();
                0
            }
            WM_INITIAL_PATHS => {
                app.confirm_initial_paths();
                0
            }
            WM_CLOSE => {
                app.on_close();
                0
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    app.cancel_job();
                    app.save_config_on_exit();
                }
                0
            }
            WM_DESTROY => {
                app.on_destroy();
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

struct WindowDropHandler(HWND);

impl DropHandler for WindowDropHandler {
    fn drag_enter(&self, paths: Vec<PathBuf>, pt: POINT) -> bool {
        app_from(self.0).is_some_and(|app| app.drag_enter(paths, pt))
    }

    fn drag_over(&self, pt: POINT) -> bool {
        app_from(self.0).is_some_and(|app| app.drag_over(pt))
    }

    fn drag_leave(&self) {
        if let Some(app) = app_from(self.0) {
            app.end_drag();
        }
    }

    fn drop_files(&self, paths: Vec<PathBuf>, pt: POINT) -> bool {
        app_from(self.0).is_some_and(|app| app.drop_paths(paths, pt))
    }
}

impl App {
    fn new(config: AppConfig, config_status: ConfigStatus, initial_paths: Vec<PathBuf>) -> Self {
        let status = if config_status == ConfigStatus::Unreadable {
            "設定ファイルを読み込めないため、既定の設定で起動しました"
        } else {
            READY_STATUS
        };
        Self {
            hwnd: Cell::new(std::ptr::null_mut()),
            dpi: Cell::new(96),
            fonts: RefCell::new(Fonts::new(96)),
            theme: WindowTheme::new(),
            position: Cell::new(config.window_position),
            protect_config_file: Cell::new(config_status.would_lose_content()),
            custom_quality: Cell::new(CustomQuality::from_config(&config)),
            config: RefCell::new(config),
            tab: Cell::new(Tab::Compress),
            drag: RefCell::new(None),
            drag_count: worker::Query::new(),
            job: RefCell::new(None),
            dropped: Mutex::new(None),
            progress: RefCell::new(worker::Progress::default()),
            anim_tick: Cell::new(0),
            status: RefCell::new(status.into()),
            closing: Cell::new(false),
            confirming_close: Cell::new(false),
            showing_summary: Cell::new(false),
            initial_paths: RefCell::new(initial_paths),
            drop_target: RefCell::new(None),
            tooltip: Cell::new(std::ptr::null_mut()),
        }
    }

    fn on_create(&self, hwnd: HWND) {
        self.hwnd.set(hwnd);
        // SAFETY: hwnd は作成中の有効なウィンドウ。
        self.dpi.set(unsafe { GetDpiForWindow(hwnd) } as i32);

        let button = |text: &str, style: i32, extra: u32, id: i32| {
            create_child(
                hwnd,
                WC_BUTTONW,
                text,
                style as u32 | WS_TABSTOP | extra,
                0,
                id,
            )
        };
        let combo = |id: i32| {
            create_child(
                hwnd,
                WC_COMBOBOXW,
                "",
                CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL | WS_GROUP,
                0,
                id,
            )
        };
        let shown = WS_VISIBLE | WS_GROUP;
        button("圧縮する", BS_OWNERDRAW, shown, ID_TAB_COMPRESS);
        button("PNG に戻す", BS_OWNERDRAW, shown, ID_TAB_RESTORE);
        button("最前面", BS_OWNERDRAW, shown, ID_TOPMOST);
        button("WebP", BS_AUTORADIOBUTTON, WS_GROUP, ID_WEBP);
        button("JPEG XL", BS_AUTORADIOBUTTON, 0, ID_JXL);
        // WS_DISABLED ではツールチップにマウス移動が届かない。STATIC のクリック通知は無視する。
        let format_help = create_child(
            hwnd,
            WC_STATICW,
            "出力形式の説明",
            SS_OWNERDRAW | SS_NOTIFY | WS_GROUP,
            0,
            ID_FORMAT_HELP,
        );
        button("全部圧縮する", BS_OWNERDRAW, WS_GROUP, ID_COMPRESS_ALL);
        let info = button("全部圧縮するの説明", BS_OWNERDRAW, WS_GROUP, ID_INFO);
        combo(ID_QUALITY);
        set_combo_items(
            combo(ID_ORIGINAL),
            &[
                "ごみ箱へ移動して PNG に置換",
                "元ファイルを残して PNG を生成",
            ],
            usize::from(!self.config.borrow().restore_replace_original),
        );
        set_combo_items(
            combo(ID_METADATA),
            &["PNG チャンクへ復元", "メタデータを除去（プレーン PNG）"],
            usize::from(!self.config.borrow().restore_keep_metadata),
        );
        button("中止", BS_OWNERDRAW, WS_GROUP, ID_CANCEL_JOB);
        button("設定", BS_OWNERDRAW, shown, ID_SETTINGS);

        let format = self.config.borrow().output_format;
        set_checked(hwnd, ID_WEBP, format == OutputFormat::WebP);
        set_checked(hwnd, ID_JXL, format == OutputFormat::Jxl);
        self.refresh_quality();
        self.create_tooltip(&[(info, COMPRESS_ALL_HELP), (format_help, FORMAT_HELP)]);
        self.apply_fonts();
        self.apply_theme();
        self.select_tab(Tab::Compress);

        let target = DropTargetRef::new(Box::new(WindowDropHandler(hwnd)));
        // SAFETY: target は WM_DESTROY で RevokeDragDrop するまで App が保持する。
        let registered = unsafe { RegisterDragDrop(hwnd, target.as_raw()) } >= 0;
        self.drop_target.replace(Some(target));
        if !registered {
            self.set_status("ドロップの受け付けを開始できませんでした。再起動してください");
        }
    }

    fn create_tooltip(&self, tools: &[(HWND, &str)]) {
        let hwnd = self.hwnd.get();
        // SAFETY: ツールチップは hwnd が所有し、hwnd と同時に破棄される。文字列は登録時にコピーされる。
        unsafe {
            let tooltip = CreateWindowExW(
                WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                std::ptr::null(),
                WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                hwnd,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            for &(tool, help) in tools {
                let mut text = wide(help);
                let info = TTTOOLINFOW {
                    // 末尾の lpReserved を含めると、comctl32 v5 では登録に失敗する。
                    cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
                    uFlags: TTF_IDISHWND | TTF_SUBCLASS,
                    hwnd,
                    uId: tool as usize,
                    lpszText: text.as_mut_ptr(),
                    ..std::mem::zeroed()
                };
                send(tooltip, TTM_ADDTOOLW, 0, &raw const info as LPARAM);
            }
            send(tooltip, TTM_SETDELAYTIME, TTDT_INITIAL as usize, 250);
            send(tooltip, TTM_SETDELAYTIME, TTDT_AUTOPOP as usize, 20_000);
            self.tooltip.set(tooltip);
        }
    }

    fn layout(&self) -> Layout {
        let mut rc = RECT::default();
        // SAFETY: rc はローカル変数。
        unsafe { GetClientRect(self.hwnd.get(), &mut rc) };
        Layout::new(rc.right, rc.bottom, self.dpi.get())
    }

    fn scaled(&self, value: i32) -> i32 {
        scale(value, self.dpi.get())
    }

    fn apply_fonts(&self) {
        let old = self.fonts.replace(Fonts::new(self.dpi.get()));
        let normal = self.fonts.borrow().normal.raw() as usize;
        let hwnd = self.hwnd.get();
        for id in COMPRESS_CONTROLS.into_iter().chain(RESTORE_CONTROLS) {
            send(child(hwnd, id), WM_SETFONT, normal, 1);
        }
        send(self.tooltip.get(), WM_SETFONT, normal, 1);
        send(
            self.tooltip.get(),
            TTM_SETMAXTIPWIDTH,
            0,
            self.scaled(380) as LPARAM,
        );
        drop(old);
    }

    fn apply_theme(&self) {
        let hwnd = self.hwnd.get();
        let mode = self.theme.current().mode;
        theme::apply_window_dark_mode(hwnd, mode);
        for id in [ID_QUALITY, ID_ORIGINAL, ID_METADATA] {
            theme::apply_control_theme(child(hwnd, id), ControlKind::Field, mode);
        }
        theme::apply_tooltip_theme(self.tooltip.get(), mode);
        theme::redraw_all(hwnd);
    }

    fn arrange(&self) {
        let hwnd = self.hwnd.get();
        let l = self.layout();
        // コンボボックスの高さには、開いたときのリスト部分も含まれる。
        let combo = |rc: &RECT| rect(rc.left, rc.top, rc.right, rc.bottom + self.scaled(160));
        for (id, rc) in [
            (ID_TAB_COMPRESS, l.tab_compress),
            (ID_TAB_RESTORE, l.tab_restore),
            (ID_TOPMOST, l.topmost),
            (ID_WEBP, l.radio_webp),
            (ID_JXL, l.radio_jxl),
            (ID_FORMAT_HELP, l.format_help),
            (ID_COMPRESS_ALL, l.compress_all),
            (ID_INFO, l.info),
            (ID_QUALITY, combo(&l.quality)),
            (ID_ORIGINAL, combo(&l.original)),
            (ID_METADATA, combo(&l.metadata)),
            (ID_CANCEL_JOB, l.cancel),
            (ID_SETTINGS, l.settings),
        ] {
            place(child(hwnd, id), &rc);
        }
        self.invalidate();
    }

    fn invalidate(&self) {
        // SAFETY: hwnd は有効なウィンドウ。NULL の矩形はクライアント領域全体を表す。
        unsafe { InvalidateRect(self.hwnd.get(), std::ptr::null(), 0) };
    }

    fn invalidate_footer(&self) {
        let footer = self.layout().footer;
        // SAFETY: invalidate と同じ。
        unsafe { InvalidateRect(self.hwnd.get(), &footer, 0) };
    }

    fn invalidate_control(&self, id: i32) {
        // SAFETY: invalidate と同じ。
        unsafe { InvalidateRect(child(self.hwnd.get(), id), std::ptr::null(), 0) };
    }

    fn set_status(&self, text: impl Into<String>) {
        self.status.replace(text.into());
        self.invalidate_footer();
    }

    fn save_config(&self) {
        let mut config = self.config.borrow_mut();
        config.window_position = self.position.get();
        if let Err(error) = config::save_config(&config) {
            drop(config);
            self.set_status(format!("設定を保存できませんでした: {error}"));
        }
    }

    /// ユーザーの操作によらない保存。
    fn save_config_on_exit(&self) {
        if !self.protect_config_file.get() {
            self.save_config();
        }
    }

    fn update_config(&self, change: impl FnOnce(&mut AppConfig)) {
        self.protect_config_file.set(false);
        change(&mut self.config.borrow_mut());
        self.save_config();
    }

    fn select_tab(&self, tab: Tab) {
        let hwnd = self.hwnd.get();
        self.tab.set(tab);
        // SAFETY: GetFocus は引数を取らない。
        let focus = unsafe { GetFocus() };
        let (hidden, shown): (&[i32], &[i32]) = match tab {
            Tab::Compress => (&RESTORE_CONTROLS, &COMPRESS_CONTROLS),
            Tab::Restore => (&COMPRESS_CONTROLS, &RESTORE_CONTROLS),
        };
        if !focus.is_null() && hidden.iter().any(|&id| child(hwnd, id) == focus) {
            let id = match tab {
                Tab::Compress => ID_TAB_COMPRESS,
                Tab::Restore => ID_TAB_RESTORE,
            };
            // SAFETY: フォーカス先は表示中のボタン。
            unsafe { SetFocus(child(hwnd, id)) };
        }
        for &id in hidden {
            set_visible(hwnd, id, false);
        }
        for &id in shown {
            set_visible(hwnd, id, true);
        }
        self.invalidate_control(ID_TAB_COMPRESS);
        self.invalidate_control(ID_TAB_RESTORE);
        self.invalidate();
    }

    fn set_format(&self, format: OutputFormat) {
        if self.config.borrow().output_format != format {
            self.update_config(|c| c.output_format = format);
            self.refresh_quality();
            self.invalidate();
        }
    }

    fn refresh_quality(&self) {
        let (labels, selected) = quality_items(&self.config.borrow(), self.custom_quality.get());
        set_combo_items(child(self.hwnd.get(), ID_QUALITY), &labels, selected);
    }

    fn apply_topmost(&self) {
        let after = if self.config.borrow().always_on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        // SAFETY: 位置と大きさは変更しない。
        unsafe {
            SetWindowPos(
                self.hwnd.get(),
                after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        self.invalidate_control(ID_TOPMOST);
    }

    fn on_command(&self, id: i32, code: u32) {
        if self.showing_summary.get() || self.confirming_close.get() || self.closing.get() {
            return;
        }
        let hwnd = self.hwnd.get();
        if code == CBN_SELCHANGE && matches!(id, ID_QUALITY | ID_ORIGINAL | ID_METADATA) {
            let Some(index) = combo_selection(child(hwnd, id)) else {
                return;
            };
            self.update_config(|c| match id {
                ID_QUALITY => select_quality(c, self.custom_quality.get(), index),
                ID_ORIGINAL => c.restore_replace_original = index == 0,
                _ => c.restore_keep_metadata = index == 0,
            });
            return;
        }
        // オーナードローのボタンは、素早く 2 回押すと 2 回目に BN_DOUBLECLICKED を送る。
        if code != BN_CLICKED && code != BN_DOUBLECLICKED {
            return;
        }
        match id {
            // IsDialogMessageW は Enter キーを IDOK として送る。
            IDOK => {
                // SAFETY: GetFocus と GetDlgCtrlID は無効な HWND に対して 0 を返すだけ。
                unsafe {
                    let focus = GetFocus();
                    if GetDlgCtrlID(focus) != IDOK && GetParent(focus) == hwnd {
                        send(focus, BM_CLICK, 0, 0);
                    }
                }
            }
            ID_TAB_COMPRESS => self.select_tab(Tab::Compress),
            ID_TAB_RESTORE => self.select_tab(Tab::Restore),
            ID_TOPMOST => {
                self.update_config(|c| c.always_on_top = !c.always_on_top);
                self.apply_topmost();
            }
            ID_WEBP => self.set_format(OutputFormat::WebP),
            ID_JXL => self.set_format(OutputFormat::Jxl),
            ID_COMPRESS_ALL => self.scan_all(),
            ID_INFO => self.show_summary(),
            ID_CANCEL_JOB => self.cancel_job(),
            ID_SETTINGS => self.open_settings(),
            _ => {}
        }
    }

    fn open_settings(&self) {
        if self.is_busy() {
            return;
        }
        let current = self.config.borrow().clone();
        if let Some(updated) = settings::show(self.hwnd.get(), &current) {
            self.update_config(|c| {
                c.write_metadata_jsonl = updated.write_metadata_jsonl;
                c.compress_replace_original = updated.compress_replace_original;
                c.vrc_dir_override = updated.vrc_dir_override;
            });
        }
    }

    fn show_summary(&self) {
        // 表示中もメインウィンドウのメッセージは処理されるので、config を借用したまま開かない。
        let config = self.config.borrow().clone();
        self.showing_summary.set(true);
        let resume = summary::show(self.hwnd.get(), config);
        self.showing_summary.set(false);
        if !resume {
            self.stop_for_exit();
        } else if !self.closing.get() {
            // 表示中に完了していれば、ここで結果を表示する。
            self.receive_worker();
        }
    }

    fn is_busy(&self) -> bool {
        self.job.borrow().is_some()
    }

    fn start(&self, request: worker::Request, zone: DropZone, status: &str) {
        if self.is_busy() || self.closing.get() {
            return;
        }
        let hwnd = self.hwnd.get();
        let job = Job {
            cancel: CancelFlag::default(),
            mailbox: Arc::new(worker::Mailbox::new(hwnd)),
            active_zone: zone,
            activity: activity_text(&request, zone, &self.config.borrow()),
        };
        // 通知の送信に失敗しても完了を検知できるよう、起動前にタイマーを確保する。
        // SAFETY: hwnd はメインウィンドウ。処理完了・起動失敗・破棄時に停止する。
        if unsafe { SetTimer(hwnd, WORKER_TIMER, WORKER_TICK_MS, None) } == 0 {
            self.set_status("処理用タイマーを開始できませんでした");
            return;
        }
        self.anim_tick.set(0);
        self.progress.replace(worker::Progress::default());
        if let Err(error) =
            worker::spawn(Arc::clone(&job.mailbox), request, Arc::clone(&job.cancel))
        {
            // SAFETY: 直前に作成したタイマーを停止する。
            unsafe { KillTimer(hwnd, WORKER_TIMER) };
            self.set_status(format!("処理を開始できませんでした: {error}"));
            return;
        }
        self.job.replace(Some(job));
        self.set_status(status);
        self.refresh_busy();
    }

    fn animate(&self) {
        let Some(zone) = self.job.borrow().as_ref().map(|job| job.active_zone) else {
            return;
        };
        let layout = self.layout();
        if let Some(rc) = layout.zone(zone, self.tab.get()) {
            self.anim_tick.set(self.anim_tick.get().wrapping_add(1));
            // SAFETY: invalidate と同じ。
            unsafe { InvalidateRect(self.hwnd.get(), &self.marquee_track(rc), 0) };
        }
    }

    /// ゾーンの上端に沿って流れるバーの領域。
    fn marquee_track(&self, zone: &RECT) -> RECT {
        rect(
            zone.left + self.scaled(16),
            zone.top + self.scaled(8),
            zone.right - self.scaled(16),
            zone.top + self.scaled(12),
        )
    }

    fn refresh_busy(&self) {
        let hwnd = self.hwnd.get();
        let busy = self.is_busy();
        set_enabled(hwnd, ID_COMPRESS_ALL, !busy);
        set_enabled(hwnd, ID_SETTINGS, !busy);
        set_enabled(hwnd, ID_CANCEL_JOB, busy);
        set_visible(hwnd, ID_CANCEL_JOB, busy);
        self.invalidate();
    }

    fn cancel_job(&self) {
        if let Some(job) = &*self.job.borrow() {
            job.cancel.store(true, Ordering::Relaxed);
        } else {
            return;
        }
        set_enabled(self.hwnd.get(), ID_CANCEL_JOB, false);
        self.set_status("中止しています...");
    }

    fn lock_dropped(&self) -> MutexGuard<'_, Option<DropRequest>> {
        self.dropped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start_dropped(&self) {
        let request = self.lock_dropped().take();
        if let Some(DropRequest { zone, paths }) = request {
            self.start_zone(zone, paths);
        }
    }

    fn start_zone(&self, zone: DropZone, paths: Vec<PathBuf>) {
        let request = {
            let config = self.config.borrow();
            match zone {
                DropZone::Lossless => worker::Request::Compress(
                    paths,
                    compress_options(&config, CompressionMode::Lossless),
                ),
                DropZone::Lossy => worker::Request::Compress(
                    paths,
                    compress_options(&config, CompressionMode::Lossy),
                ),
                DropZone::Restore => {
                    let options = restore_options(&config);
                    if may_strip_existing_png(&options) {
                        worker::Request::CountPngs(paths, options)
                    } else {
                        worker::Request::Restore(paths, options)
                    }
                }
            }
        };
        self.start(request, zone, "処理しています...");
    }

    fn scan_all(&self) {
        if self.is_busy() {
            return;
        }
        let dir = config::detect_vrc_screenshot_dir(&self.config.borrow());
        match dir {
            Some(dir) if dir.is_dir() => self.start(
                worker::Request::Scan(dir),
                DropZone::Lossless,
                "未圧縮の PNG を集計しています...",
            ),
            other => {
                let looked = other
                    .map(|d| format!("\n\n確認した場所: {}", d.display()))
                    .unwrap_or_default();
                message_box(
                    self.hwnd.get(),
                    &format!(
                        "VRChat のスクリーンショットフォルダが見つかりませんでした。\n右下の設定ボタンからフォルダを指定してください。{looked}"
                    ),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    fn receive_worker(&self) {
        let mailbox = match &*self.job.borrow() {
            Some(job) => Arc::clone(&job.mailbox),
            None => return,
        };
        // 終了確認や要約の表示中に完了を処理すると、結果のダイアログが重なって開く。
        let modal = self.confirming_close.get() || self.showing_summary.get();
        let (progress, completion) = mailbox.take(!modal);
        if modal && mailbox.completion_pending() {
            // モーダルから復帰したときに必ず receive_worker を呼ぶため、完了後は描画を続けない。
            // SAFETY: finish_job と同じ。停止済みの場合は何も起きない。
            unsafe { KillTimer(self.hwnd.get(), WORKER_TIMER) };
        }
        if let Some(progress) = progress {
            // 最後の 1 枚を変換した後に、索引の更新と元ファイルのごみ箱への移動が続く。
            if progress.completed >= progress.summary.total {
                self.set_status("仕上げの処理をしています...");
            }
            self.progress.replace(progress);
            self.invalidate_footer();
        }
        match completion {
            Some(worker::Completion::Scanned(result)) => self.on_scanned(result),
            Some(worker::Completion::PngsCounted {
                inputs,
                options,
                count,
            }) => self.on_pngs_counted(inputs, options, count),
            Some(worker::Completion::Finished { restored, result }) => {
                self.on_finished(restored, result);
            }
            None => {}
        }
    }

    /// 処理中の状態を解除し、中止が要求されていたかどうかを返す。
    fn finish_job(&self) -> bool {
        // SAFETY: 動いていないタイマーを止めても失敗するだけ。
        unsafe { KillTimer(self.hwnd.get(), WORKER_TIMER) };
        let cancelled = self
            .job
            .take()
            .is_some_and(|job| job.cancel.load(Ordering::Relaxed));
        self.refresh_busy();
        cancelled
    }

    fn close_if_requested(&self) -> bool {
        if self.closing.get() {
            // SAFETY: 処理は完了しており、ワーカースレッドからの通知はもう届かない。
            unsafe { DestroyWindow(self.hwnd.get()) };
        }
        self.closing.get()
    }

    fn on_scanned(&self, result: AppResult<ScanResult>) {
        let hwnd = self.hwnd.get();
        let cancelled = self.finish_job();
        if self.close_if_requested() {
            return;
        }
        if cancelled {
            self.set_status("中止しました");
            return;
        }
        self.set_status(READY_STATUS);
        let scan = match result {
            Ok(scan) => scan,
            Err(error) => {
                message_box(hwnd, &worker::failure_text(&error), MB_OK | MB_ICONERROR);
                return;
            }
        };
        if scan.files.is_empty() {
            message_box(
                hwnd,
                "未圧縮の PNG ファイルはありませんでした。",
                MB_OK | MB_ICONINFORMATION,
            );
            return;
        }
        let text = {
            let config = self.config.borrow();
            format!(
                "未圧縮の PNG ファイルが {} 枚 ({}) 見つかりました。\n［{}］に圧縮しますか？\n\n{}",
                format_count(scan.files.len()),
                format_bytes(scan.total_bytes),
                action_label(DropZone::Lossless, &config),
                if config.compress_replace_original {
                    "元ファイルはごみ箱へ移動します。"
                } else {
                    "元ファイルは残します。"
                }
            )
        };
        if message_box(hwnd, &text, MB_YESNO | MB_ICONQUESTION) == IDYES {
            self.start_zone(DropZone::Lossless, scan.files);
        }
    }

    fn on_pngs_counted(
        &self,
        inputs: Vec<PathBuf>,
        mut options: RestoreOptions,
        count: AppResult<usize>,
    ) {
        let hwnd = self.hwnd.get();
        let cancelled = self.finish_job();
        if self.close_if_requested() {
            return;
        }
        if cancelled {
            self.set_status("中止しました");
            return;
        }
        self.set_status(READY_STATUS);
        let count = match count {
            Ok(count) => count,
            Err(error) => {
                message_box(hwnd, &worker::failure_text(&error), MB_OK | MB_ICONERROR);
                return;
            }
        };
        if count > 0 {
            let text = format!(
                "ドロップされた項目に PNG ファイルが {} 枚含まれています。\n既存 PNG のメタデータも除去して置換しますか？\n\n「いいえ」を選ぶと、既存の PNG は変更せずに WebP / JPEG XL だけを PNG に戻します。",
                format_count(count)
            );
            options.allow_strip_existing_png =
                message_box(hwnd, &text, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) == IDYES;
        }
        self.start(
            worker::Request::Restore(inputs, options),
            DropZone::Restore,
            "処理しています...",
        );
    }

    fn on_finished(&self, restored: bool, result: AppResult<BatchSummary>) {
        let hwnd = self.hwnd.get();
        let flagged = self.finish_job();
        if self.close_if_requested() {
            return;
        }
        let summary = match result {
            Ok(summary) => summary,
            Err(AppError::Cancelled) => {
                let summary = self.progress.borrow().summary.clone();
                self.set_status(worker::finished_status(&summary, restored, true));
                return;
            }
            Err(error) => {
                self.set_status("処理を完了できませんでした");
                message_box(hwnd, &worker::failure_text(&error), MB_OK | MB_ICONERROR);
                return;
            }
        };
        let cancelled = flagged && self.progress.borrow().completed < summary.total;
        self.set_status(worker::finished_status(&summary, restored, cancelled));
        let report = worker::problem_report(&summary);
        {
            let mut progress = self.progress.borrow_mut();
            if !cancelled {
                progress.completed = summary.total;
            }
            progress.summary = summary;
        }
        self.invalidate_footer();
        if let Some(report) = report {
            message_box(hwnd, &report, MB_OK | MB_ICONWARNING);
        }
    }

    fn confirm_initial_paths(&self) {
        let paths = self.initial_paths.take();
        if paths.is_empty() {
            return;
        }
        let zone = match self.tab.get() {
            Tab::Compress => DropZone::Lossless,
            Tab::Restore => DropZone::Restore,
        };
        let text = format!(
            "{} 個の項目が渡されました。\n現在選択中のモード（{}）で処理しますか？",
            format_count(paths.len()),
            action_label(zone, &self.config.borrow())
        );
        if message_box(self.hwnd.get(), &text, MB_YESNO | MB_ICONQUESTION) == IDYES {
            self.start_zone(zone, paths);
        }
    }

    fn on_close(&self) {
        let hwnd = self.hwnd.get();
        if self.closing.get() || self.confirming_close.get() || self.showing_summary.get() {
            return;
        }
        if self.is_busy() {
            self.confirming_close.set(true);
            let answer = message_box(
                hwnd,
                "処理中です。中止して終了しますか？\n処理中のファイルが片付いてから終了します。",
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            );
            self.confirming_close.set(false);
            if answer == IDYES {
                self.closing.set(true);
                self.cancel_job();
            }
            // 確認中に完了していれば、ここで結果を表示するかウィンドウを閉じる。
            self.receive_worker();
            return;
        }
        // SAFETY: hwnd は有効で、処理中のワーカースレッドはない。
        unsafe { DestroyWindow(hwnd) };
    }

    fn stop_for_exit(&self) {
        // メッセージボックスを開いたまま破棄された場合に、その続きで新しい処理を始めさせない。
        self.closing.set(true);
        if let Some(job) = self.job.take() {
            job.mailbox.disconnect();
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.drag_count.cancel();
        self.drag.take();
        self.lock_dropped().take();
        // SAFETY: 動いていないタイマーを止めても失敗するだけ。
        unsafe {
            KillTimer(self.hwnd.get(), WORKER_TIMER);
            KillTimer(self.hwnd.get(), HOVER_TIMER);
        }
    }

    fn on_destroy(&self) {
        self.stop_for_exit();
        self.save_config_on_exit();
        // SAFETY: ドロップ先は、登録したスレッドで解除してから保持していた参照を返す。
        unsafe {
            RevokeDragDrop(self.hwnd.get());
            self.drop_target.replace(None);
            PostQuitMessage(0);
        }
    }

    fn hit_test(&self, screen: POINT) -> Option<HitTarget> {
        let mut pt = screen;
        // SAFETY: pt はローカル変数。
        unsafe { ScreenToClient(self.hwnd.get(), &mut pt) };
        self.layout().hit_test(pt, self.tab.get())
    }

    /// メッセージボックスや設定ダイアログの表示中は、親ウィンドウが無効になっている。
    fn accepts_drop(&self) -> bool {
        // SAFETY: hwnd は有効なウィンドウ。
        !self.closing.get()
            && !self.showing_summary.get()
            && !self.is_busy()
            && self.lock_dropped().is_none()
            && unsafe { IsWindowEnabled(self.hwnd.get()) } != 0
    }

    fn drag_enter(&self, paths: Vec<PathBuf>, pt: POINT) -> bool {
        if !self.accepts_drop() {
            return false;
        }
        // ネットワーク上のパスでは存在確認だけでも時間がかかるため、ファイルだけでも UI スレッドでは数えない。
        let started = self
            .drag_count
            .start(move |cancel| pipeline::count_input_files_cancellable(&paths, Some(cancel)));
        self.drag.replace(Some(Drag {
            count: if started.is_ok() {
                DragCount::Counting
            } else {
                DragCount::Failed
            },
            target: None,
            hover: HoverSwitch::new(Instant::now()),
        }));
        // カーソルを止めている間は DragOver の間隔が保証されないため、タイマーでも確認する。
        // SAFETY: タイマーは end_drag で止める。
        unsafe { SetTimer(self.hwnd.get(), HOVER_TIMER, HOVER_POLL_MS, None) };
        self.drag_over(pt)
    }

    fn drag_over(&self, pt: POINT) -> bool {
        self.receive_drag_count();
        let target = self.hit_test(pt);
        let changed = match &mut *self.drag.borrow_mut() {
            Some(drag) => std::mem::replace(&mut drag.target, target) != target,
            None => return false,
        };
        if changed {
            self.invalidate();
        }
        self.check_hover();
        self.accepts_drop() && matches!(target, Some(HitTarget::Zone(_)))
    }

    fn receive_drag_count(&self) {
        let Some(result) = self.drag_count.take() else {
            return;
        };
        if let Some(drag) = &mut *self.drag.borrow_mut() {
            drag.count = result.map_or(DragCount::Failed, DragCount::Counted);
        }
        self.invalidate();
    }

    fn check_hover(&self) {
        let switch_to = match &mut *self.drag.borrow_mut() {
            Some(drag) => drag
                .hover
                .update(drag.target, self.tab.get(), Instant::now()),
            None => None,
        };
        if let Some(tab) = switch_to {
            self.select_tab(tab);
        }
    }

    fn end_drag(&self) {
        // SAFETY: 動いていないタイマーを止めても失敗するだけ。
        unsafe { KillTimer(self.hwnd.get(), HOVER_TIMER) };
        self.drag_count.cancel();
        self.drag.replace(None);
        self.invalidate();
    }

    fn drop_paths(&self, paths: Vec<PathBuf>, pt: POINT) -> bool {
        if self.drag.borrow().is_none() {
            return false;
        }
        self.end_drag();
        let Some(HitTarget::Zone(zone)) = self.hit_test(pt) else {
            return false;
        };
        if !self.accepts_drop() {
            return false;
        }
        // ドラッグ元のアプリを待たせないよう、処理の開始は Drop から戻った後に行う。
        let mut dropped = self.lock_dropped();
        *dropped = Some(DropRequest { zone, paths });
        // SAFETY: ポインタは渡さない。
        let posted = unsafe { PostMessageW(self.hwnd.get(), WM_DROPPED, 0, 0) } != 0;
        if !posted {
            *dropped = None;
        }
        posted
    }

    fn paint(&self, dc: HDC, area: &RECT) {
        let mut client = RECT::default();
        // SAFETY: client はローカル変数。
        unsafe { GetClientRect(self.hwnd.get(), &mut client) };
        let l = self.layout();
        let fonts = self.fonts.borrow();
        let palette = self.theme.current().palette;
        paint_buffered(dc, area, |canvas| {
            canvas.fill(&client, palette.window_bg);
            canvas.fill(&l.header_line, palette.line);
            let label =
                |text: &str, rc: &RECT| canvas.text(text, &fonts.normal, palette.text, rc, DT_LEFT);
            match self.tab.get() {
                Tab::Compress => {
                    label("出力形式:", &l.format_label);
                    self.paint_zone(
                        canvas,
                        &fonts,
                        DropZone::Lossless,
                        &l.zone_lossless,
                        l.zone_lossless.bottom,
                    );
                    self.paint_zone(
                        canvas,
                        &fonts,
                        DropZone::Lossy,
                        &l.zone_lossy,
                        l.quality.top,
                    );
                    label("品質:", &l.quality_label);
                }
                Tab::Restore => {
                    self.paint_zone(
                        canvas,
                        &fonts,
                        DropZone::Restore,
                        &l.zone_restore,
                        l.zone_restore.bottom,
                    );
                    label("元ファイルの扱い", &l.original_label);
                    label("メタデータの扱い", &l.metadata_label);
                }
            }
            self.paint_footer(canvas, &fonts, &l);
        });
    }

    /// `text_bottom` より下はコントロールの領域として空けておく。
    fn paint_zone(
        &self,
        canvas: &Canvas,
        fonts: &Fonts,
        zone: DropZone,
        rc: &RECT,
        text_bottom: i32,
    ) {
        let palette = self.theme.current().palette;
        let (style, title, lines) = match zone {
            DropZone::Lossless => (
                &palette.lossless,
                "可逆圧縮",
                [
                    "（画質劣化なし・標準）",
                    "ファイル / フォルダをここにドロップ",
                ],
            ),
            DropZone::Lossy => (
                &palette.lossy,
                "非可逆圧縮",
                ["（容量優先・不可逆）", "選んだ画像をここにドロップ"],
            ),
            DropZone::Restore => (
                &palette.restore,
                "PNG に戻す",
                [
                    ".webp / .jxl ファイルやフォルダをここにドロップ",
                    "（ごみ箱に元画像があれば無劣化復元）",
                ],
            ),
        };
        let drag = self.drag.borrow();
        let dragged = drag
            .as_ref()
            .filter(|d| d.target == Some(HitTarget::Zone(zone)))
            .map(|d| d.count);
        let hot = dragged.is_some() && self.accepts_drop();
        let job = self.job.borrow();
        let active = job.as_ref().filter(|job| job.active_zone == zone);
        let blocked = job.is_some() && active.is_none();

        let (background, border, width) = if hot {
            (style.hot_bg, style.hot_border, self.scaled(3))
        } else if active.is_some() {
            (style.bg, style.hot_border, self.scaled(2).max(2))
        } else if blocked {
            (palette.window_bg, palette.line, self.scaled(1).max(1))
        } else {
            (style.bg, style.border, self.scaled(1).max(1))
        };
        canvas.round_rect(rc, background, border, width, self.scaled(8));
        if active.is_some() {
            let track = self.marquee_track(rc);
            canvas.fill(&track, palette.progress_track);
            let bar = marquee_bar(&track, self.anim_tick.get());
            canvas.fill(&bar, style.hot_border);
        }

        let title_height = self.scaled(30);
        let line_height = self.scaled(20);
        let top = (rc.top + text_bottom - title_height - line_height * 2) / 2;
        let row = |offset: i32, height: i32| {
            rect(
                rc.left + self.scaled(8),
                top + offset,
                rc.right - self.scaled(8),
                top + offset + height,
            )
        };
        let title_color = if hot {
            style.hot_border
        } else if blocked {
            palette.disabled_text
        } else {
            palette.text
        };
        canvas.text(
            title,
            &fonts.title,
            title_color,
            &row(0, title_height),
            DT_CENTER,
        );
        let message = |text: &str, font: &GdiObject, color| {
            canvas.text(
                text,
                font,
                color,
                &row(title_height, line_height * 2),
                DT_CENTER,
            );
        };
        if let Some(job) = active {
            canvas.text(
                &job.activity,
                &fonts.bold,
                style.hot_border,
                &row(title_height, line_height),
                DT_CENTER,
            );
            canvas.text(
                "完了までドロップできません",
                &fonts.normal,
                palette.subtext,
                &row(title_height + line_height, line_height),
                DT_CENTER,
            );
        } else if blocked {
            message(
                "別の変換が進行中のため受付停止中",
                &fonts.normal,
                palette.disabled_text,
            );
        } else if let Some(count) = dragged {
            if hot {
                let text = drop_preview(count, zone, &self.config.borrow());
                message(&text, &fonts.bold, style.hot_border);
            } else {
                message("いまはドロップできません", &fonts.bold, palette.subtext);
            }
        } else {
            for (index, line) in lines.iter().enumerate() {
                canvas.text(
                    line,
                    &fonts.normal,
                    palette.subtext,
                    &row(title_height + line_height * index as i32, line_height),
                    DT_CENTER,
                );
            }
        }
    }

    fn paint_footer(&self, canvas: &Canvas, fonts: &Fonts, l: &Layout) {
        let palette = self.theme.current().palette;
        let line = rect(
            l.footer.left,
            l.footer.top,
            l.footer.right,
            l.footer.top + self.scaled(1).max(1),
        );
        canvas.fill(&line, palette.line);

        let progress = self.progress.borrow();
        let bar = &l.progress_bar;
        canvas.fill(bar, palette.progress_track);
        if progress.summary.total > 0 {
            let done = progress.completed.min(progress.summary.total) as i64;
            let width = i64::from(bar.right - bar.left) * done / progress.summary.total as i64;
            canvas.fill(
                &rect(bar.left, bar.top, bar.left + width as i32, bar.bottom),
                palette.accent,
            );
        }
        canvas.text(
            &progress.text(),
            &fonts.normal,
            palette.text,
            &l.progress_text,
            DT_LEFT,
        );
        let status = if self.is_busy() {
            &l.status_busy
        } else {
            &l.status
        };
        canvas.text(
            &self.status.borrow(),
            &fonts.normal,
            palette.text,
            status,
            DT_LEFT,
        );
    }

    fn draw_radio(&self, id: i32, draw: &NMCUSTOMDRAW) {
        let radio = draw.hdr.hwndFrom;
        let state = send(radio, BM_GETSTATE, 0, 0) as u32;
        let checked = state & BST_CHECKED != 0;
        let pressed = state & BST_PUSHED != 0;
        let focused = state & BST_FOCUS != 0
            && send(radio, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0;
        let theme = self.theme.current();
        let palette = theme.palette;
        let color = if draw.uItemState & CDIS_DISABLED != 0 {
            palette.disabled_text
        } else {
            palette.text
        };
        let text = if id == ID_WEBP { "WebP" } else { "JPEG XL" };
        let rc = &draw.rc;
        paint_buffered(draw.hdc, rc, |canvas| {
            canvas.fill(rc, palette.window_bg);
            let mark =
                canvas.radio_mark(rc, checked, pressed, theme.mode.is_dark(), self.dpi.get());
            let label = rect(mark + self.scaled(4), rc.top, rc.right, rc.bottom);
            canvas.text(text, &self.fonts.borrow().normal, color, &label, DT_LEFT);
            if focused {
                let inset = self.scaled(3);
                canvas.focus_rect(&rect(
                    mark + self.scaled(2),
                    rc.top + inset,
                    rc.right - inset,
                    rc.bottom - inset,
                ));
            }
        });
    }

    fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let fonts = self.fonts.borrow();
        let palette = self.theme.current().palette;
        let id = item.CtlID as i32;
        let rc = &item.rcItem;
        let pressed = item.itemState & ODS_SELECTED != 0;
        let disabled = item.itemState & ODS_DISABLED != 0;
        let focused = item.itemState & ODS_FOCUS != 0 && item.itemState & ODS_NOFOCUSRECT == 0;
        let radius = self.scaled(4);
        let color = if disabled {
            palette.disabled_text
        } else {
            palette.text
        };
        let framed = |canvas: &Canvas, active: bool| {
            let fill = if pressed {
                palette.surface_pressed
            } else if active {
                palette.accent_light
            } else {
                palette.surface_bg
            };
            let border = if active {
                palette.accent
            } else {
                palette.control_border
            };
            canvas.round_rect(rc, fill, border, self.scaled(1).max(1), radius);
        };

        paint_buffered(item.hDC, rc, |canvas| {
            canvas.fill(rc, palette.window_bg);
            match id {
                ID_TAB_COMPRESS | ID_TAB_RESTORE => {
                    let (tab, text) = if id == ID_TAB_COMPRESS {
                        (Tab::Compress, "圧縮する")
                    } else {
                        (Tab::Restore, "PNG に戻す")
                    };
                    if self.tab.get() == tab {
                        canvas.text(text, &fonts.bold, palette.accent, rc, DT_CENTER);
                        let underline =
                            rect(rc.left, rc.bottom - self.scaled(3), rc.right, rc.bottom);
                        canvas.fill(&underline, palette.accent);
                    } else {
                        canvas.text(text, &fonts.bold, palette.subtext, rc, DT_CENTER);
                    }
                }
                ID_TOPMOST => {
                    let active = self.config.borrow().always_on_top;
                    framed(canvas, active);
                    let color = if active {
                        palette.accent
                    } else {
                        palette.subtext
                    };
                    let split = rc.left + self.scaled(32);
                    canvas.text(
                        "📌",
                        &fonts.symbol,
                        color,
                        &rect(rc.left + self.scaled(6), rc.top, split, rc.bottom),
                        DT_CENTER,
                    );
                    canvas.text(
                        "最前面",
                        &fonts.normal,
                        color,
                        &rect(split, rc.top, rc.right - self.scaled(6), rc.bottom),
                        DT_CENTER,
                    );
                }
                ID_FORMAT_HELP | ID_INFO => {
                    let text = if id == ID_INFO { "i" } else { "?" };
                    let color = if pressed {
                        palette.text
                    } else {
                        palette.accent
                    };
                    canvas.circle_text(
                        rc,
                        self.scaled(14),
                        self.scaled(1).max(1),
                        color,
                        text,
                        &fonts.badge,
                    );
                }
                ID_SETTINGS => {
                    framed(canvas, false);
                    canvas.text("⚙", &fonts.symbol, color, rc, DT_CENTER);
                }
                ID_COMPRESS_ALL => {
                    framed(canvas, !disabled);
                    let color = if disabled {
                        palette.disabled_text
                    } else {
                        palette.accent
                    };
                    canvas.text("全部圧縮する", &fonts.normal, color, rc, DT_CENTER);
                }
                _ => {
                    framed(canvas, false);
                    canvas.text("中止", &fonts.normal, color, rc, DT_CENTER);
                }
            }
            if focused {
                // バッジは小さいので、内側に描くと丸と重なる。
                let inset = if id == ID_INFO { 0 } else { self.scaled(3) };
                canvas.focus_rect(&rect(
                    rc.left + inset,
                    rc.top + inset,
                    rc.right - inset,
                    rc.bottom - inset,
                ));
            }
        });
    }
}

const WEBP_PRESETS: [(&str, u8); 3] = [("高画質", 92), ("標準", 85), ("小容量", 75)];
const JXL_PRESETS: [(&str, f32); 3] = [("高画質", 0.5), ("標準", 1.0), ("小容量", 2.0)];

fn quality_text(config: &AppConfig) -> String {
    match config.output_format {
        OutputFormat::WebP => webp_quality_text(config.webp_lossy_quality),
        OutputFormat::Jxl => jxl_quality_text(config.jxl_lossy_distance),
    }
}

fn webp_quality_text(quality: u8) -> String {
    format!("q={quality}")
}

fn jxl_quality_text(distance: f32) -> String {
    format!("d={distance:?}")
}

fn webp_preset(quality: u8) -> Option<usize> {
    WEBP_PRESETS.iter().position(|(_, q)| *q == quality)
}

fn jxl_preset(distance: f32) -> Option<usize> {
    JXL_PRESETS
        .iter()
        .position(|(_, d)| (d - distance).abs() < 0.001)
}

/// 起動時の設定ファイルで指定されていた、プリセット以外の品質。
#[derive(Clone, Copy, Default)]
struct CustomQuality {
    webp: Option<u8>,
    jxl: Option<f32>,
}

impl CustomQuality {
    fn from_config(config: &AppConfig) -> Self {
        let (webp, jxl) = (config.webp_lossy_quality, config.jxl_lossy_distance);
        Self {
            webp: webp_preset(webp).is_none().then_some(webp),
            jxl: jxl_preset(jxl).is_none().then_some(jxl),
        }
    }
}

/// 品質コンボボックスの項目と選択位置。
/// プリセット以外の値があれば、プリセットを選択中でも末尾に「カスタム」として加える。
fn quality_items(config: &AppConfig, custom: CustomQuality) -> (Vec<String>, usize) {
    let (mut labels, selected, custom): (Vec<String>, _, _) = match config.output_format {
        OutputFormat::WebP => (
            WEBP_PRESETS
                .iter()
                .map(|(name, q)| format!("{name} (q={q})"))
                .collect(),
            webp_preset(config.webp_lossy_quality),
            custom.webp.map(webp_quality_text),
        ),
        OutputFormat::Jxl => (
            JXL_PRESETS
                .iter()
                .map(|(name, d)| format!("{name} (d={d:?})"))
                .collect(),
            jxl_preset(config.jxl_lossy_distance),
            custom.jxl.map(jxl_quality_text),
        ),
    };
    let selected = selected.unwrap_or(labels.len());
    labels.extend(custom.map(|text| format!("カスタム ({text})")));
    (labels, selected)
}

/// プリセットより後ろの位置は「カスタム」を表す。
fn select_quality(config: &mut AppConfig, custom: CustomQuality, index: usize) {
    match config.output_format {
        OutputFormat::WebP => {
            let preset = WEBP_PRESETS.get(index).map(|(_, quality)| *quality);
            if let Some(quality) = preset.or(custom.webp) {
                config.webp_lossy_quality = quality;
            }
        }
        OutputFormat::Jxl => {
            let preset = JXL_PRESETS.get(index).map(|(_, distance)| *distance);
            if let Some(distance) = preset.or(custom.jxl) {
                config.jxl_lossy_distance = distance;
            }
        }
    }
}

fn action_label(zone: DropZone, config: &AppConfig) -> String {
    let format = config.output_format.display_name();
    match zone {
        DropZone::Lossless => format!("可逆 {format}"),
        DropZone::Lossy => format!("非可逆 {format} ({})", quality_text(config)),
        DropZone::Restore => "PNG に戻す".into(),
    }
}

/// 進行中のゾーンに表示する文言。
fn activity_text(request: &worker::Request, zone: DropZone, config: &AppConfig) -> String {
    match request {
        worker::Request::Scan(_) => "未圧縮 PNG を確認中...".into(),
        worker::Request::CountPngs(..) => "既存の PNG を確認中...".into(),
        worker::Request::Compress(..) | worker::Request::Restore(..) => {
            format!("［{}］で変換中...", action_label(zone, config))
        }
    }
}

/// `track` の左端の外から右端の外まで繰り返し流れるバーのうち、`track` の中に見える部分。
fn marquee_bar(track: &RECT, tick: u32) -> RECT {
    let width = track.right - track.left;
    let bar = width * 3 / 10;
    let left =
        track.left - bar + (width + bar) * (tick % MARQUEE_TICKS) as i32 / MARQUEE_TICKS as i32;
    rect(
        left.max(track.left),
        track.top,
        (left + bar).min(track.right),
        track.bottom,
    )
}

/// 拡張子と設定から判定できる変換候補。ドラッグ中にはファイル本体を読み込まない。
fn target_count(counts: DragFileCounts, zone: DropZone, config: &AppConfig) -> usize {
    match zone {
        DropZone::Lossless => {
            counts.png
                + match config.output_format {
                    OutputFormat::WebP => counts.jxl,
                    OutputFormat::Jxl => counts.webp,
                }
        }
        DropZone::Lossy => counts.total(),
        DropZone::Restore => {
            let strips_png = may_strip_existing_png(&restore_options(config));
            counts.webp + counts.jxl + if strips_png { counts.png } else { 0 }
        }
    }
}

fn drop_preview(count: DragCount, zone: DropZone, config: &AppConfig) -> String {
    let counts = match count {
        DragCount::Counting => return "対象ファイルを数えています…".into(),
        DragCount::Counted(counts) => counts,
        DragCount::Failed => return "変換候補を集計できませんでした".into(),
    };
    let count = target_count(counts, zone, config);
    let action = action_label(zone, config);
    let images = format_count(count);
    if counts.warning_count > 0 {
        return format!("一部読取失敗 / ［{action}］の候補 {images} 枚");
    }
    if count == 0 {
        return "変換対象の画像ファイルがありません".into();
    }
    if zone == DropZone::Restore {
        if count > counts.webp + counts.jxl {
            let restore = format_count(counts.webp + counts.jxl);
            let png = format_count(counts.png);
            return format!("復元 {restore} 枚 / 既存 PNG {png} 枚はメタデータ除去を確認");
        }
        return format!("{images} 枚の画像を［{action}］");
    }
    // WebP / JPEG XL の非可逆圧縮済み画像は変換時にスキップされる。
    if count > counts.png {
        return format!("［{action}］への変換候補 {images} 枚");
    }
    format!("{images} 枚の画像を［{action}］に変換")
}

fn original_action(replace: bool) -> OriginalFileAction {
    if replace {
        OriginalFileAction::Trash
    } else {
        OriginalFileAction::Keep
    }
}

fn compress_options(config: &AppConfig, mode: CompressionMode) -> CompressOptions {
    CompressOptions {
        format: config.output_format,
        mode,
        webp_quality: f32::from(config.webp_lossy_quality),
        jxl_distance: config.jxl_lossy_distance,
        original_action: original_action(config.compress_replace_original),
        write_jsonl: config.write_metadata_jsonl,
        ..CompressOptions::default()
    }
}

fn restore_options(config: &AppConfig) -> RestoreOptions {
    RestoreOptions {
        original_action: original_action(config.restore_replace_original),
        keep_metadata: config.restore_keep_metadata,
        write_jsonl: config.write_metadata_jsonl,
        ..RestoreOptions::default()
    }
}

/// 入力に PNG が含まれていると、既存の PNG を書き換えることになる設定かどうか。
fn may_strip_existing_png(options: &RestoreOptions) -> bool {
    !options.keep_metadata && options.original_action != OriginalFileAction::Keep
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn with_hidden_window(test: impl FnOnce(&App)) {
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                // SAFETY: App が解放される前に同じスレッドで破棄する。
                unsafe { DestroyWindow(self.0) };
            }
        }
        // Unreadable にして、テスト終了時にユーザーの設定ファイルを更新させない。
        let app = App::new(AppConfig::default(), ConfigStatus::Unreadable, Vec::new());
        // SAFETY: 非表示のウィンドウを同じスレッド上で作成・破棄する。
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_STANDARD_CLASSES | ICC_WIN95_CLASSES,
            });
            assert!(create_window(&app));
        }
        let _window = Window(app.hwnd.get());
        test(&app);
    }

    #[test]
    fn format_help_accepts_mouse_messages_without_taking_focus() {
        use windows_sys::Win32::UI::Controls::{TTM_GETTOOLINFOW, TTM_RELAYEVENT};
        use windows_sys::Win32::UI::Shell::{
            DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass,
        };

        unsafe extern "system" fn observe(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
            _: usize,
            data: usize,
        ) -> LRESULT {
            // SAFETY: TTM_RELAYEVENT は MSG を指す。data は登録解除まで生存する Cell。
            unsafe {
                if msg == TTM_RELAYEVENT && (*(lp as *const MSG)).message == WM_MOUSEMOVE {
                    (*(data as *const Cell<bool>)).set(true);
                }
                DefSubclassProc(hwnd, msg, wp, lp)
            }
        }

        let relayed = Cell::new(false);
        // SAFETY: 各ハンドルとテキストバッファは同期メッセージの処理中に有効。
        with_hidden_window(|app| unsafe {
            let hwnd = app.hwnd.get();
            let help = child(hwnd, ID_FORMAT_HELP);
            let style = GetWindowLongW(help, GWL_STYLE) as u32;
            let enabled = IsWindowEnabled(help);
            let hit = send(help, WM_NCHITTEST, 0, 0);
            let expected = wide(FORMAT_HELP);
            let mut text = vec![0u16; expected.len().max(1024)];
            let mut tool = TTTOOLINFOW {
                cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
                hwnd,
                uId: help as usize,
                lpszText: text.as_mut_ptr(),
                ..std::mem::zeroed()
            };
            let registered = send(
                app.tooltip.get(),
                TTM_GETTOOLINFOW,
                0,
                &raw mut tool as LPARAM,
            );
            let tip = app.tooltip.get();
            SetWindowSubclass(tip, Some(observe), 0, &raw const relayed as usize);
            send(help, WM_MOUSEMOVE, 0, 0);
            RemoveWindowSubclass(tip, Some(observe), 0);
            send(help, WM_LBUTTONDOWN, 1, 0);
            send(help, WM_LBUTTONUP, 0, 0);
            let focused = GetFocus();

            assert_ne!(enabled, 0);
            assert_eq!(style & (WS_TABSTOP | WS_DISABLED), 0);
            assert_eq!(hit, HTCLIENT as isize);
            assert_ne!(focused, help);
            assert_ne!(registered, 0);
            assert_ne!(tool.uFlags & TTF_SUBCLASS, 0);
            assert!(relayed.get(), "ホバーがツールチップに通知される");
            assert!(text.starts_with(&expected));
        });
    }

    #[test]
    fn leave_and_drop_clear_the_pending_drag_and_hover_timer() {
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;

        with_hidden_window(|app| {
            let hwnd = app.hwnd.get();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.png"), b"abc").unwrap();
            let paths = vec![dir.path().to_owned()];
            let zone = app.layout().zone_lossless;
            let mut pt = POINT {
                x: zone.left + 1,
                y: zone.top + 1,
            };
            // SAFETY: pt はローカル変数。ウィンドウとタイマーはテストが所有する。
            unsafe {
                assert_ne!(ClientToScreen(hwnd, &mut pt), 0);
                assert!(app.drag_enter(paths.clone(), pt));
                app.end_drag();
                assert!(app.drag.borrow().is_none());
                assert_eq!(KillTimer(hwnd, HOVER_TIMER), 0);

                assert!(app.drag_enter(paths.clone(), pt));
                let until = Instant::now() + Duration::from_secs(10);
                while matches!(
                    app.drag.borrow().as_ref().unwrap().count,
                    DragCount::Counting
                ) {
                    assert!(Instant::now() < until);
                    send(hwnd, WM_TIMER, HOVER_TIMER, 0);
                    std::thread::yield_now();
                }
                assert!(matches!(
                    app.drag.borrow().as_ref().unwrap().count,
                    DragCount::Counted(DragFileCounts { png: 1, .. })
                ));
                assert!(app.drop_paths(paths.clone(), pt));
                assert!(app.drag.borrow().is_none());
                assert_eq!(KillTimer(hwnd, HOVER_TIMER), 0);
                assert!(!app.drag_enter(paths, pt));
            }
        });
    }

    #[test]
    fn summary_defers_completion_and_stops_animation_until_resume() {
        with_hidden_window(|app| {
            let hwnd = app.hwnd.get();
            app.start_zone(DropZone::Lossless, Vec::new());
            app.showing_summary.set(true);
            let mailbox = Arc::clone(&app.job.borrow().as_ref().unwrap().mailbox);
            let until = Instant::now() + Duration::from_secs(10);
            while !mailbox.completion_pending() {
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }
            send(hwnd, WM_TIMER, WORKER_TIMER, 0);
            assert_eq!(app.anim_tick.get(), 1);
            assert!(app.is_busy() && mailbox.completion_pending());
            // SAFETY: メインウィンドウはこのテストが所有する。
            assert_eq!(unsafe { KillTimer(hwnd, WORKER_TIMER) }, 0);
            app.showing_summary.set(false);
            app.receive_worker();
            assert!(!app.is_busy() && !mailbox.completion_pending());
            assert!(app.accepts_drop());
        });
    }

    #[test]
    fn hovering_an_inactive_tab_switches_after_300ms() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let restore = Some(HitTarget::Tab(Tab::Restore));
        let mut hover = HoverSwitch::new(start);

        assert_eq!(hover.update(restore, Tab::Compress, at(0)), None);
        assert_eq!(hover.update(restore, Tab::Compress, at(299)), None);
        assert_eq!(hover.update(None, Tab::Compress, at(310)), None);
        assert_eq!(hover.update(restore, Tab::Compress, at(320)), None);
        assert_eq!(hover.update(restore, Tab::Compress, at(619)), None);
        assert_eq!(
            hover.update(restore, Tab::Compress, at(620)),
            Some(Tab::Restore)
        );
        assert_eq!(hover.update(restore, Tab::Restore, at(2000)), None);
    }

    #[test]
    fn quality_presets_follow_output_format() {
        let mut config = AppConfig::default();
        let custom = CustomQuality::from_config(&config);
        let (labels, selected) = quality_items(&config, custom);
        assert_eq!(labels, ["高画質 (q=92)", "標準 (q=85)", "小容量 (q=75)"]);
        assert_eq!(selected, 1);

        config.output_format = OutputFormat::Jxl;
        let (labels, selected) = quality_items(&config, custom);
        assert_eq!(labels, ["高画質 (d=0.5)", "標準 (d=1.0)", "小容量 (d=2.0)"]);
        assert_eq!(selected, 1);

        select_quality(&mut config, custom, 2);
        assert_eq!(config.jxl_lossy_distance, 2.0);
        assert_eq!(config.webp_lossy_quality, 85);
    }

    #[test]
    fn custom_quality_can_be_selected_again_after_a_preset() {
        let mut config = AppConfig {
            webp_lossy_quality: 80,
            jxl_lossy_distance: 1.5,
            ..AppConfig::default()
        };
        let custom = CustomQuality::from_config(&config);
        for (format, label) in [
            (OutputFormat::WebP, "カスタム (q=80)"),
            (OutputFormat::Jxl, "カスタム (d=1.5)"),
        ] {
            config.output_format = format;
            let (labels, index) = quality_items(&config, custom);
            assert_eq!((labels.len(), labels[index].as_str()), (4, label));

            select_quality(&mut config, custom, 0);
            assert_eq!(quality_items(&config, custom), (labels, 0));
            select_quality(&mut config, custom, index);
            assert_eq!(quality_items(&config, custom).1, index);
        }
        assert_eq!(config.webp_lossy_quality, 80);
        assert_eq!(config.jxl_lossy_distance, 1.5);
    }

    #[test]
    fn drop_preview_describes_the_action() {
        let mut config = AppConfig::default();
        let counted = |png, webp, jxl| {
            DragCount::Counted(DragFileCounts {
                png,
                webp,
                jxl,
                warning_count: 0,
            })
        };
        assert_eq!(
            drop_preview(counted(3, 5, 0), DropZone::Lossless, &config),
            "3 枚の画像を［可逆 WebP］に変換"
        );
        assert_eq!(
            drop_preview(counted(1, 1, 0), DropZone::Lossy, &config),
            "［非可逆 WebP (q=85)］への変換候補 2 枚"
        );
        config.output_format = OutputFormat::Jxl;
        assert_eq!(
            drop_preview(counted(1200, 0, 0), DropZone::Lossy, &config),
            "1,200 枚の画像を［非可逆 JPEG XL (d=1.0)］に変換"
        );
        assert_eq!(
            drop_preview(counted(0, 1, 1), DropZone::Restore, &config),
            "2 枚の画像を［PNG に戻す］"
        );
        assert_eq!(
            drop_preview(counted(0, 0, 1), DropZone::Lossless, &config),
            "変換対象の画像ファイルがありません"
        );
        assert_eq!(
            drop_preview(DragCount::Counting, DropZone::Lossless, &config),
            "対象ファイルを数えています…"
        );
        assert_eq!(
            drop_preview(DragCount::Failed, DropZone::Restore, &config),
            "変換候補を集計できませんでした"
        );
        config.restore_keep_metadata = false;
        config.restore_replace_original = true;
        assert!(
            drop_preview(counted(3, 1, 1), DropZone::Restore, &config)
                .contains("復元 2 枚 / 既存 PNG 3 枚")
        );
        let partial = DragCount::Counted(DragFileCounts {
            warning_count: 1,
            ..Default::default()
        });
        assert!(drop_preview(partial, DropZone::Lossless, &config).contains("一部読取失敗"));
    }

    #[test]
    fn target_count_depends_on_zone_and_config() {
        let counts = DragFileCounts {
            png: 100,
            webp: 10,
            jxl: 1,
            warning_count: 0,
        };
        for (output_format, lossless) in [(OutputFormat::WebP, 101), (OutputFormat::Jxl, 110)] {
            let config = AppConfig {
                output_format,
                ..AppConfig::default()
            };
            assert_eq!(target_count(counts, DropZone::Lossless, &config), lossless);
            assert_eq!(target_count(counts, DropZone::Lossy, &config), 111);
        }
        for (keep_metadata, replace, expected) in [
            (true, true, 11),
            (true, false, 11),
            (false, false, 11),
            (false, true, 111),
        ] {
            let config = AppConfig {
                restore_keep_metadata: keep_metadata,
                restore_replace_original: replace,
                ..AppConfig::default()
            };
            assert_eq!(target_count(counts, DropZone::Restore, &config), expected);
        }
    }

    #[test]
    fn activity_describes_the_running_request() {
        let config = AppConfig::default();
        let compress = worker::Request::Compress(Vec::new(), CompressOptions::default());
        assert_eq!(
            activity_text(&compress, DropZone::Lossy, &config),
            "［非可逆 WebP (q=85)］で変換中..."
        );
        let scan = worker::Request::Scan(PathBuf::new());
        assert_eq!(
            activity_text(&scan, DropZone::Lossless, &config),
            "未圧縮 PNG を確認中..."
        );
    }

    #[test]
    fn marquee_bar_moves_right_inside_the_track() {
        let track = rect(28, 92, 412, 96);
        let bars: Vec<RECT> = (0..MARQUEE_TICKS).map(|t| marquee_bar(&track, t)).collect();
        for bar in &bars {
            assert!(track.left <= bar.left && bar.left <= bar.right && bar.right <= track.right);
            assert_eq!((bar.top, bar.bottom), (track.top, track.bottom));
        }
        assert!(
            bars.windows(2)
                .all(|pair| pair[0].right < pair[1].right || pair[0].left < pair[1].left)
        );
        assert_eq!(marquee_bar(&track, MARQUEE_TICKS).right, bars[0].right);
        assert_eq!(marquee_bar(&track, u32::MAX).left, bars[31].left);
    }

    #[test]
    fn options_reflect_config() {
        let config = AppConfig {
            output_format: OutputFormat::Jxl,
            jxl_lossy_distance: 0.5,
            compress_replace_original: false,
            restore_keep_metadata: false,
            write_metadata_jsonl: false,
            ..AppConfig::default()
        };
        let compress = compress_options(&config, CompressionMode::Lossy);
        assert_eq!(compress.format, OutputFormat::Jxl);
        assert_eq!(compress.jxl_distance, 0.5);
        assert_eq!(compress.original_action, OriginalFileAction::Keep);
        assert!(!compress.write_jsonl && !compress.force && !compress.dry_run);

        let restore = restore_options(&config);
        assert_eq!(restore.original_action, OriginalFileAction::Trash);
        assert!(!restore.keep_metadata && restore.recycle_lookup && !restore.write_jsonl);
        assert!(!restore.allow_strip_existing_png);
    }

    #[test]
    fn existing_png_needs_confirmation_only_when_stripping_and_replacing() {
        for (keep_metadata, replace, expected) in [
            (false, true, true),
            (false, false, false),
            (true, true, false),
            (true, false, false),
        ] {
            let options = restore_options(&AppConfig {
                restore_keep_metadata: keep_metadata,
                restore_replace_original: replace,
                ..AppConfig::default()
            });
            assert_eq!(may_strip_existing_png(&options), expected);
        }
    }
}
