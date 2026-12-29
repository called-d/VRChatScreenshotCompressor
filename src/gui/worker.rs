//! バックグラウンドスレッドでの処理と、UI スレッドへの通知。

use crate::cli::{error_text, format_count, size_change};
use crate::pipeline;
use crate::types::{
    AppError, AppResult, BatchSummary, CancelFlag, CompressOptions, FileOutcome, FileProgressEvent,
    ProgressCallback, RestoreOptions, ScanResult,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// lparam は `post` で渡した `Box<WorkerMessage>`。
pub const WM_WORKER: u32 = WM_APP + 1;

pub enum Request {
    Scan(PathBuf),
    Compress(Vec<PathBuf>, CompressOptions),
    Restore(Vec<PathBuf>, RestoreOptions),
}

pub enum WorkerMessage {
    Progress(FileProgressEvent),
    Scanned(AppResult<ScanResult>),
    Finished(AppResult<BatchSummary>),
}

pub fn spawn(hwnd: HWND, request: Request, cancel: CancelFlag) -> std::io::Result<()> {
    let window = hwnd as isize;
    std::thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || {
            let progress: ProgressCallback = Arc::new(move |event| {
                post(window, WM_WORKER, WorkerMessage::Progress(event));
            });
            let message = match request {
                Request::Scan(root) => {
                    WorkerMessage::Scanned(guarded(|| pipeline::scan_uncompressed_pngs(&root)))
                }
                Request::Compress(inputs, options) => WorkerMessage::Finished(guarded(|| {
                    pipeline::run_compress(&inputs, &options, Some(progress), Some(cancel))
                })),
                Request::Restore(inputs, options) => WorkerMessage::Finished(guarded(|| {
                    pipeline::run_restore(&inputs, &options, Some(progress), Some(cancel))
                })),
            };
            post(window, WM_WORKER, message);
        })
        .map(|_| ())
}

/// パニック時も完了通知を必ず送り、UI が処理中のまま戻らなくなるのを防ぐ。
fn guarded<T>(run: impl FnOnce() -> AppResult<T>) -> AppResult<T> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        Err(AppError::Io(std::io::Error::other(
            "処理中に内部エラーが発生しました",
        )))
    })
}

/// 値の所有権をメッセージとして渡す。受信側は `take` で受け取る。
pub fn post<T>(window: isize, message: u32, value: T) {
    let raw = Box::into_raw(Box::new(value));
    // SAFETY: 送信に失敗した場合は受信側に届かないので、ここで所有権を取り戻して解放する。
    unsafe {
        if PostMessageW(window as HWND, message, 0, raw as LPARAM) == 0 {
            drop(Box::from_raw(raw));
        }
    }
}

/// SAFETY: lparam は同じ型 T で `post` されたもので、1 回だけ呼び出すこと。
pub unsafe fn take<T>(lparam: LPARAM) -> T {
    unsafe { *Box::from_raw(lparam as *mut T) }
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

pub fn finished_status(summary: &BatchSummary, cancelled: bool) -> String {
    if summary.total == 0 && !cancelled {
        return "対象の画像はありませんでした".into();
    }
    let mut text = format!("完了: {}枚", format_count(summary.converted));
    if summary.rescued_from_recycle > 0 {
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

    #[test]
    fn status_after_compression() {
        let mut summary = BatchSummary {
            total: 24,
            converted: 24,
            ..BatchSummary::default()
        };
        assert_eq!(
            finished_status(&summary, false),
            "完了: 24枚 / スキップ: 0枚"
        );
        summary.failed = 2;
        assert_eq!(
            finished_status(&summary, false),
            "完了: 24枚 / スキップ: 0枚 / 失敗: 2枚"
        );
        assert_eq!(
            finished_status(&BatchSummary::default(), false),
            "対象の画像はありませんでした"
        );
    }

    #[test]
    fn status_after_restore_reports_rescued_files() {
        let summary = BatchSummary {
            total: 5,
            converted: 4,
            rescued_from_recycle: 3,
            skipped: 1,
            ..BatchSummary::default()
        };
        assert_eq!(
            finished_status(&summary, false),
            "完了: 4枚（うちごみ箱から無劣化復元: 3枚） / スキップ: 1枚"
        );
        assert!(finished_status(&summary, true).starts_with("中止しました"));
    }

    #[test]
    fn progress_does_not_go_backwards() {
        let event = |completed, input, output| FileProgressEvent {
            completed,
            total: 24,
            current_path: PathBuf::from("a.png"),
            outcome: FileOutcome::Converted {
                input_bytes: 1,
                output_bytes: 1,
                rescued_from_recycle: false,
            },
            total_input_bytes: input,
            total_output_bytes: output,
        };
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
    fn panics_become_errors() {
        assert!(guarded::<()>(|| panic!("テスト用のパニック")).is_err());
    }
}
