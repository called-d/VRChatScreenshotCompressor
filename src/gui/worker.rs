//! バックグラウンドスレッドでの処理と、UI スレッドへの通知。

use crate::cli::{error_text, format_count, size_change};
use crate::pipeline;
use crate::types::{
    AppError, AppResult, BatchSummary, CancelFlag, CompressOptions, FileOutcome, FileProgressEvent,
    ProgressCallback, RestoreOptions, ScanResult,
};
use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// `Mailbox` に通知があることだけを伝える。wparam と lparam は使わない。
pub const WM_WORKER: u32 = WM_APP + 1;

pub enum Request {
    Scan(PathBuf),
    /// 復元の前に、入力に含まれる既存の PNG を数える。
    CountPngs(Vec<PathBuf>, RestoreOptions),
    Compress(Vec<PathBuf>, CompressOptions),
    Restore(Vec<PathBuf>, RestoreOptions),
}

/// 1 つの処理につき 1 回だけ届く完了通知。
pub enum Completion {
    Scanned(AppResult<ScanResult>),
    PngsCounted {
        inputs: Vec<PathBuf>,
        options: RestoreOptions,
        count: AppResult<usize>,
    },
    Finished {
        restored: bool,
        result: AppResult<BatchSummary>,
    },
}

/// ワーカースレッドから UI スレッドへの通知を保持する。処理ごとに新しく作る。
///
/// 進捗は集計済みの最新値だけを保持し、取り出されるまでは次のウィンドウメッセージを送らない。
/// メッセージが届かなくても通知は残るため、UI 側はタイマーで `take` を呼べば取りこぼさない。
pub struct Mailbox {
    /// UI スレッドを起こす。成功したかどうかを返す。
    wake: Box<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<MailboxState>,
}

#[derive(Default)]
struct MailboxState {
    progress: Progress,
    progress_changed: bool,
    completion: Option<Completion>,
    wake_pending: bool,
    disconnected: bool,
}

impl Mailbox {
    pub fn new(hwnd: HWND) -> Self {
        let window = hwnd as isize;
        Self::with_wake(move || {
            // SAFETY: ポインタは渡さない。WM_DESTROY で通知先を切り離す。
            unsafe { PostMessageW(window as HWND, WM_WORKER, 0, 0) != 0 }
        })
    }

    fn with_wake(wake: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            wake: Box::new(wake),
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, MailboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report(&self, event: &FileProgressEvent) {
        let mut state = self.lock();
        state.progress.apply(event);
        state.progress_changed = true;
        self.notify(&mut state);
    }

    fn complete(&self, completion: Completion) {
        let mut state = self.lock();
        state.completion = Some(completion);
        self.notify(&mut state);
    }

    fn notify(&self, state: &mut MailboxState) {
        if !state.disconnected && !state.wake_pending {
            state.wake_pending = (self.wake)();
        }
    }

    /// 強制終了中に HWND が別のウィンドウへ再利用されても、そこへ通知を送らない。
    pub fn disconnect(&self) {
        self.lock().disconnected = true;
    }

    pub fn completion_pending(&self) -> bool {
        self.lock().completion.is_some()
    }

    /// 前回から変化した進捗と、完了通知を取り出す。
    /// `with_completion` が偽なら、完了通知は次に取り出すまで残しておく。
    pub fn take(&self, with_completion: bool) -> (Option<Progress>, Option<Completion>) {
        let mut state = self.lock();
        state.wake_pending = false;
        let changed = std::mem::take(&mut state.progress_changed);
        let progress = changed.then(|| state.progress.clone());
        let completion = with_completion.then(|| state.completion.take()).flatten();
        (progress, completion)
    }
}

pub fn spawn(mailbox: Arc<Mailbox>, request: Request, cancel: CancelFlag) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || {
            let completion = run(request, &mailbox, cancel);
            mailbox.complete(completion);
        })
        .map(|_| ())
}

fn run(request: Request, mailbox: &Arc<Mailbox>, cancel: CancelFlag) -> Completion {
    let progress: ProgressCallback = {
        let mailbox = Arc::clone(mailbox);
        Arc::new(move |event| mailbox.report(&event))
    };
    match request {
        Request::Scan(root) => Completion::Scanned(guarded(|| {
            pipeline::scan_uncompressed_pngs_cancellable(&root, Some(cancel))
        })),
        Request::CountPngs(inputs, options) => {
            let count = guarded(|| count_pngs(&inputs, &cancel));
            Completion::PngsCounted {
                inputs,
                options,
                count,
            }
        }
        Request::Compress(inputs, options) => Completion::Finished {
            restored: false,
            result: guarded(|| {
                pipeline::run_compress(&inputs, &options, Some(progress), Some(cancel))
            }),
        },
        Request::Restore(inputs, options) => Completion::Finished {
            restored: true,
            result: guarded(|| {
                pipeline::run_restore(&inputs, &options, Some(progress), Some(cancel))
            }),
        },
    }
}

fn count_pngs(inputs: &[PathBuf], cancel: &CancelFlag) -> AppResult<usize> {
    Ok(pipeline::count_input_files_cancellable(inputs, Some(Arc::clone(cancel)))?.png)
}

/// パニック時も完了通知を必ず残し、UI が処理中のまま戻らなくなるのを防ぐ。
fn guarded<T>(run: impl FnOnce() -> AppResult<T>) -> AppResult<T> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        Err(AppError::Io(std::io::Error::other(
            "処理中に内部エラーが発生しました",
        )))
    })
}

/// UI スレッドが所有する。開始ごとに受信側を交換するため、キャンセルと送信が
/// 競合しても別の世代の結果を受け取ることはない。
pub struct Query<T> {
    pending: RefCell<Option<Pending<T>>>,
}

struct Pending<T> {
    cancel: CancelFlag,
    result: std::sync::mpsc::Receiver<AppResult<T>>,
}

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl<T: Send + 'static> Query<T> {
    pub fn new() -> Self {
        Self {
            pending: RefCell::new(None),
        }
    }

    pub fn start(
        &self,
        run: impl FnOnce(CancelFlag) -> AppResult<T> + Send + 'static,
    ) -> std::io::Result<()> {
        self.cancel();
        let cancel = CancelFlag::default();
        let flag = Arc::clone(&cancel);
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("query".into())
            .spawn(move || {
                if !flag.load(Ordering::Acquire) {
                    let _ = sender.send(guarded(|| run(flag)));
                }
            })?;
        self.pending.replace(Some(Pending { cancel, result }));
        Ok(())
    }

    pub fn cancel(&self) {
        self.pending.take();
    }

    pub fn take(&self) -> Option<AppResult<T>> {
        let mut pending = self.pending.borrow_mut();
        let result = pending.as_ref()?.result.try_recv().ok()?;
        pending.take();
        Some(result)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub summary: BatchSummary,
    pub completed: usize,
}

impl Progress {
    /// ワーカースレッドが並列に通知するため、件数が前後して届いても表示を後退させない。
    pub fn apply(&mut self, event: &FileProgressEvent) {
        let s = &mut self.summary;
        s.total = event.total;
        s.total_input_bytes = s.total_input_bytes.max(event.total_input_bytes);
        s.total_output_bytes = s.total_output_bytes.max(event.total_output_bytes);
        self.completed = self.completed.max(event.completed);
        match event.outcome {
            FileOutcome::Converted {
                rescued_from_recycle,
                ..
            } => {
                s.converted += 1;
                s.rescued_from_recycle += usize::from(rescued_from_recycle);
            }
            FileOutcome::Indexed => s.converted += 1,
            FileOutcome::Skipped { .. } => s.skipped += 1,
            FileOutcome::Failed { .. } => s.failed += 1,
        }
    }

    pub fn text(&self) -> String {
        let s = &self.summary;
        if s.total == 0 {
            return String::new();
        }
        let counts = format!(
            "{} / {} 枚",
            format_count(self.completed),
            format_count(s.total)
        );
        if s.total_input_bytes == 0 {
            return counts;
        }
        format!(
            "{counts} ({})",
            size_change(s.total_input_bytes, s.total_output_bytes)
        )
    }
}

/// `restored` が真なら、ごみ箱から復元した枚数を 0 枚でも表示する。
pub fn finished_status(summary: &BatchSummary, restored: bool, cancelled: bool) -> String {
    if summary.total == 0 && !cancelled {
        return "対象の画像はありませんでした".into();
    }
    let mut text = format!("完了: {}枚", format_count(summary.converted));
    if restored {
        text += &format!(
            "（うちごみ箱から無劣化復元: {}枚）",
            format_count(summary.rescued_from_recycle)
        );
    }
    text += &format!(" / スキップ: {}枚", format_count(summary.skipped));
    if summary.failed > 0 {
        text += &format!(" / 失敗: {}枚", format_count(summary.failed));
    }
    if cancelled {
        text.insert_str(0, "中止しました - ");
    }
    text
}

/// エラーと警告があれば、メッセージボックスに表示する本文を返す。
pub fn problem_report(summary: &BatchSummary) -> Option<String> {
    const MAX_ITEMS: usize = 8;
    let mut text = String::new();
    for (label, items) in [("エラー", &summary.errors), ("警告", &summary.warnings)] {
        if items.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text += &format!("{label}: {} 件\n", format_count(items.len()));
        for (path, message) in items.iter().take(MAX_ITEMS) {
            let name = path.file_name().unwrap_or(path.as_os_str());
            text += &format!("・{}: {message}\n", name.to_string_lossy());
        }
        if items.len() > MAX_ITEMS {
            text += &format!("ほか {} 件\n", format_count(items.len() - MAX_ITEMS));
        }
    }
    (!text.is_empty()).then_some(text)
}

pub fn failure_text(error: &AppError) -> String {
    format!("処理を完了できませんでした。\n\n{}", error_text(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn status_after_compression() {
        let mut summary = BatchSummary {
            total: 24,
            converted: 24,
            ..BatchSummary::default()
        };
        assert_eq!(
            finished_status(&summary, false, false),
            "完了: 24枚 / スキップ: 0枚"
        );
        summary.failed = 2;
        assert_eq!(
            finished_status(&summary, false, false),
            "完了: 24枚 / スキップ: 0枚 / 失敗: 2枚"
        );
        assert_eq!(
            finished_status(&BatchSummary::default(), false, false),
            "対象の画像はありませんでした"
        );
    }

    #[test]
    fn status_after_restore_reports_rescued_files() {
        let mut summary = BatchSummary {
            total: 5,
            converted: 4,
            rescued_from_recycle: 3,
            skipped: 1,
            ..BatchSummary::default()
        };
        assert_eq!(
            finished_status(&summary, true, false),
            "完了: 4枚（うちごみ箱から無劣化復元: 3枚） / スキップ: 1枚"
        );
        assert!(finished_status(&summary, true, true).starts_with("中止しました"));

        summary.rescued_from_recycle = 0;
        assert_eq!(
            finished_status(&summary, true, false),
            "完了: 4枚（うちごみ箱から無劣化復元: 0枚） / スキップ: 1枚"
        );
    }

    fn converted_event(
        completed: usize,
        total: usize,
        input: u64,
        output: u64,
    ) -> FileProgressEvent {
        FileProgressEvent {
            completed,
            total,
            current_path: PathBuf::from("a.png"),
            outcome: FileOutcome::Converted {
                input_bytes: 1,
                output_bytes: 1,
                rescued_from_recycle: false,
            },
            total_input_bytes: input,
            total_output_bytes: output,
        }
    }

    fn finished() -> Completion {
        Completion::Finished {
            restored: false,
            result: Ok(BatchSummary::default()),
        }
    }

    #[test]
    fn mailbox_wakes_once_until_the_notifications_are_taken() {
        const COUNT: usize = 20_000;
        let wakes = Arc::new(AtomicUsize::new(0));
        let mailbox = {
            let wakes = Arc::clone(&wakes);
            Mailbox::with_wake(move || {
                wakes.fetch_add(1, Ordering::Relaxed);
                true
            })
        };
        for i in 1..=COUNT {
            mailbox.report(&converted_event(i, COUNT, 0, 0));
        }
        mailbox.complete(finished());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        let (progress, completion) = mailbox.take(true);
        let progress = progress.unwrap();
        assert_eq!(
            (progress.completed, progress.summary.converted),
            (COUNT, COUNT)
        );
        assert!(matches!(completion, Some(Completion::Finished { .. })));
        assert!(matches!(mailbox.take(true), (None, None)));

        mailbox.report(&converted_event(1, COUNT, 0, 0));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        mailbox.disconnect();
        mailbox.take(true);
        mailbox.complete(finished());
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn completion_survives_failed_wakes_and_can_be_deferred() {
        let mailbox = Arc::new(Mailbox::with_wake(|| false));
        let worker = Arc::clone(&mailbox);
        std::thread::spawn(move || {
            worker.report(&converted_event(1, 1, 0, 0));
            worker.complete(finished());
        })
        .join()
        .unwrap();

        assert!(matches!(mailbox.take(false), (Some(_), None)));
        assert!(matches!(mailbox.take(false), (None, None)));
        assert!(matches!(mailbox.take(true), (None, Some(_))));
    }

    #[test]
    fn counting_pngs_covers_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        for name in ["a.png", "b.webp", "sub/c.PNG"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let cancel = CancelFlag::default();
        let count = |inputs: &[PathBuf]| count_pngs(inputs, &cancel);
        assert_eq!(count(&[dir.path().join("b.webp")]).unwrap(), 0);
        assert_eq!(count(&[dir.path().join("a.png"), sub]).unwrap(), 2);
        assert_eq!(count(&[dir.path().to_path_buf()]).unwrap(), 2);
        assert_eq!(
            count(&[dir.path().to_owned(), dir.path().join("a.png")]).unwrap(),
            2
        );

        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            count(&[dir.path().to_path_buf()]),
            Err(AppError::Cancelled)
        ));
    }

    #[test]
    fn progress_does_not_go_backwards() {
        let event = |completed, input, output| converted_event(completed, 24, input, output);
        let mut progress = Progress::default();
        assert_eq!(progress.text(), "");
        progress.apply(&event(18, 103_179_878, 14_889_779));
        progress.apply(&event(17, 100_000_000, 14_000_000));
        assert_eq!(progress.text(), "18 / 24 枚 (98.4 MB → 14.2 MB, -85%)");
        assert_eq!(progress.summary.converted, 2);
    }

    #[test]
    fn report_lists_errors_before_warnings_and_truncates() {
        assert_eq!(problem_report(&BatchSummary::default()), None);
        let summary = BatchSummary {
            errors: (0..10)
                .map(|i| (PathBuf::from(format!("C:/x/{i}.png")), "壊れている".into()))
                .collect(),
            warnings: vec![(PathBuf::from("C:/x/w.png"), "衝突".into())],
            ..BatchSummary::default()
        };
        let text = problem_report(&summary).unwrap();
        assert!(text.contains("エラー: 10 件") && text.contains("ほか 2 件"));
        assert!(text.find("エラー").unwrap() < text.find("警告: 1 件").unwrap());
        assert!(text.contains("・0.png: 壊れている") && !text.contains("8.png"));
    }

    #[test]
    fn query_delivers_only_the_latest_result() {
        use std::sync::mpsc;
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

        let query = Query::<u32>::new();
        let (release, blocked) = mpsc::channel::<()>();
        let (flag_sender, flag) = mpsc::channel();
        query
            .start(move |cancel| {
                flag_sender.send(cancel).unwrap();
                let _ = blocked.recv();
                Ok(1)
            })
            .unwrap();
        let first = flag.recv_timeout(TIMEOUT).unwrap();
        assert!(query.take().is_none());

        query.start(|_| Ok(2)).unwrap();
        assert!(first.load(Ordering::Acquire), "再開始で前の処理を中止する");
        release.send(()).unwrap();
        let until = std::time::Instant::now() + TIMEOUT;
        loop {
            if let Some(result) = query.take() {
                assert_eq!(result.unwrap(), 2);
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        assert!(query.take().is_none());

        query.start(|_| Ok(3)).unwrap();
        query.cancel();
        assert!(query.take().is_none());
    }

    #[test]
    fn dropping_a_query_cancels_it() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let query = Query::<()>::new();
        query
            .start(move |cancel| {
                sender.send(cancel).unwrap();
                Ok(())
            })
            .unwrap();
        let cancel = receiver.recv().unwrap();
        drop(query);
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn panics_become_errors() {
        assert!(guarded::<()>(|| panic!("テスト用のパニック")).is_err());
    }
}
