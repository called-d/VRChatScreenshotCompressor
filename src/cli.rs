use crate::types::{
    AppError, AppResult, BatchSummary, CompressOptions, CompressionMode, FileOutcome,
    FileProgressEvent, IndexOptions, OriginalFileAction, OutputFormat, ProgressCallback,
    RestoreOptions, SkipReason,
};
use crate::{config, pipeline};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const EXIT_FAILURE: u8 = 1;
const EXIT_USAGE: u8 = 2;

const HELP: &str = "\
VRChat のスクリーンショットを WebP / JPEG XL に圧縮し、PNG へ戻すツール

使い方:
  VRChatScreenshotCompressor.exe                     GUI を起動する
  VRChatScreenshotCompressor.exe compress [<PATHS>...] [OPTIONS]
  VRChatScreenshotCompressor.exe restore <PATHS>... [OPTIONS]
  VRChatScreenshotCompressor.exe index [<PATHS>...] [OPTIONS]

compress: 画像を圧縮する
  --vrc-dir              VRChat のスクリーンショットフォルダを自動検出して対象にする
  --format <webp|jxl>    出力形式（既定: webp）
  --lossy                非可逆モードで圧縮する（省略時は可逆モード）
  --quality <FLOAT>      非可逆時の品質（WebP: 1-100 既定 85 / JXL distance: 0.1-15.0 既定 1.0）
  --trash | --delete | --keep
                         元ファイルの扱い（既定: --trash ごみ箱へ移動）
  --no-jsonl             metadata.jsonl を出力しない
  --force                サイズが小さくならないファイルも変換する
  --dry-run              変換せずに対象ファイル数と処理予定だけを表示する

restore: WebP / JPEG XL を PNG に戻す
  --trash | --delete | --keep
                         元の WebP / JXL の扱い（既定: --trash ごみ箱へ移動）
  --strip-metadata       メタデータを復元せずプレーンな PNG を出力する
                         （--trash か --delete も指定すると、既存の PNG からもメタデータを除去する）
  --no-recycle-lookup    ごみ箱内の元ファイルを探さず、現在のファイルからデコードする
  --no-jsonl             metadata.jsonl を更新しない
  --dry-run              変換せずに対象ファイル数と処理予定だけを表示する

index: 画像を変換せず metadata.jsonl だけを生成・更新する
  --vrc-dir              VRChat のスクリーンショットフォルダ全体を対象にする
  --dry-run              書き込まずに対象ファイル数だけを表示する

共通:
  -h, --help             このヘルプを表示する
  -V, --version          バージョンを表示する

終了コード: 0 = 成功、1 = 失敗したファイルがある、2 = 引数の誤り";

#[derive(Debug, Clone)]
enum Command {
    Help,
    Version,
    Compress {
        paths: Vec<PathBuf>,
        vrc_dir: bool,
        options: CompressOptions,
    },
    Restore {
        paths: Vec<PathBuf>,
        options: RestoreOptions,
    },
    Index {
        paths: Vec<PathBuf>,
        vrc_dir: bool,
        options: IndexOptions,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Compress,
    Restore,
    Index,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    /// 値は、実行ファイルのアイコンにドロップされたパス。
    Gui(Vec<PathBuf>),
    Cli,
}

/// `args` には実行ファイル名を除いた引数を渡す。
///
/// GUI を起動するのは、引数がないか、すべて実在するパスの場合に限る。
/// サブコマンドの誤記などは CLI に渡し、引数の誤りとして終了させる。
pub fn launch_mode(args: &[OsString]) -> LaunchMode {
    let is_command = args
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| matches!(arg, "compress" | "restore" | "index" | "help"));
    if !is_command
        && args
            .iter()
            .all(|arg| !is_flag(arg) && Path::new(arg).exists())
    {
        LaunchMode::Gui(args.iter().map(PathBuf::from).collect())
    } else {
        LaunchMode::Cli
    }
}

fn is_flag(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

/// `args` には実行ファイル名を除いた引数を渡す。
pub fn run_cli(args: &[String]) -> ExitCode {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    run_cli_os(&args)
}

/// Unicode として不正な文字を含むパスも、そのまま処理対象にできる `run_cli`。
pub fn run_cli_os(args: &[OsString]) -> ExitCode {
    match parse_args(args) {
        Ok(Command::Help) => {
            print_line(HELP);
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            print_line(concat!(
                "VRChatScreenshotCompressor ",
                env!("CARGO_PKG_VERSION")
            ));
            ExitCode::SUCCESS
        }
        Ok(command) => execute(command),
        Err(message) => usage_error(&message),
    }
}

fn execute(command: Command) -> ExitCode {
    let (operation, mut inputs, vrc_dir, dry_run) = match &command {
        Command::Compress {
            paths,
            vrc_dir,
            options,
        } => (
            Operation::Compress,
            paths.clone(),
            *vrc_dir,
            options.dry_run,
        ),
        Command::Restore { paths, options } => {
            (Operation::Restore, paths.clone(), false, options.dry_run)
        }
        Command::Index {
            paths,
            vrc_dir,
            options,
        } => (Operation::Index, paths.clone(), *vrc_dir, options.dry_run),
        Command::Help | Command::Version => return ExitCode::SUCCESS,
    };

    if let Some(missing) = inputs.iter().find(|p| !p.exists()) {
        return usage_error(&format!("パスが見つかりません: {}", missing.display()));
    }
    if vrc_dir {
        match config::detect_vrc_screenshot_dir(&config::load_config()) {
            Some(dir) if dir.is_dir() => {
                print_line(&format!(
                    "VRChat スクリーンショットフォルダ: {}",
                    dir.display()
                ));
                inputs.push(dir);
            }
            Some(dir) => {
                print_error(&format!(
                    "エラー: VRChat スクリーンショットフォルダが見つかりません: {}",
                    dir.display()
                ));
                return ExitCode::from(EXIT_FAILURE);
            }
            None => {
                print_error("エラー: VRChat スクリーンショットフォルダを検出できませんでした。");
                return ExitCode::from(EXIT_FAILURE);
            }
        }
    }

    let count_only = operation == Operation::Index && dry_run;
    let planned = Arc::new(AtomicUsize::new(0));
    let progress: ProgressCallback = {
        let planned = Arc::clone(&planned);
        Arc::new(move |event: FileProgressEvent| {
            if is_planned(&event.outcome) {
                planned.fetch_add(1, Ordering::Relaxed);
            }
            if !count_only {
                print_line(&progress_line(&event));
            }
        })
    };
    let result: AppResult<BatchSummary> = match &command {
        Command::Compress { options, .. } => {
            pipeline::run_compress(&inputs, options, Some(progress), None)
        }
        Command::Restore { options, .. } => {
            pipeline::run_restore(&inputs, options, Some(progress), None)
        }
        Command::Index { options, .. } => {
            pipeline::run_index(&inputs, options, Some(progress), None)
        }
        Command::Help | Command::Version => return ExitCode::SUCCESS,
    };

    match result {
        Ok(summary) => {
            let planned = planned.load(Ordering::Relaxed);
            let text = if count_only {
                index_dry_run_text(planned)
            } else if dry_run {
                dry_run_text(&summary, planned)
            } else {
                summary_text(operation, &summary)
            };
            print_line(&text);
            for (path, message) in &summary.warnings {
                print_error(&format!("警告: {}: {message}", path.display()));
            }
            for (path, message) in &summary.errors {
                print_error(&format!("エラー: {}: {message}", path.display()));
            }
            if summary.failed > 0 || !summary.errors.is_empty() {
                ExitCode::from(EXIT_FAILURE)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            print_error(&format!("エラー: {}", error_text(&error)));
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

fn parse_args(args: &[OsString]) -> Result<Command, String> {
    let Some((name, rest)) = args.split_first() else {
        return Ok(Command::Help);
    };
    let name = name.to_string_lossy();
    let operation = match &*name {
        "help" | "-h" | "--help" => return Ok(Command::Help),
        "-V" | "--version" => return Ok(Command::Version),
        "compress" => Operation::Compress,
        "restore" => Operation::Restore,
        "index" => Operation::Index,
        other if is_flag(OsStr::new(other)) => {
            return Err(format!("不明なオプションです: {other}"));
        }
        other => return Err(format!("不明なコマンドか、存在しないパスです: {other}")),
    };
    parse_operation(operation, rest)
}

fn parse_operation(operation: Operation, args: &[OsString]) -> Result<Command, String> {
    use Operation::{Compress, Index, Restore};

    let mut paths = Vec::new();
    let mut vrc_dir = false;
    let mut action = None;
    let mut quality = None;
    let mut dry_run = false;
    let mut write_jsonl = true;
    let mut compress = CompressOptions::default();
    let mut restore = RestoreOptions::default();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            paths.extend(iter.by_ref().map(PathBuf::from));
            break;
        }
        if !is_flag(arg) {
            if arg.is_empty() {
                return Err("空のパスが指定されています".into());
            }
            paths.push(PathBuf::from(arg));
            continue;
        }
        let arg = arg.to_string_lossy();
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_owned())),
            None => (&*arg, None),
        };
        let takes_value = operation == Compress && matches!(flag, "--format" | "--quality");
        if inline.is_some() && !takes_value {
            return Err(format!("不明なオプションです: {arg}"));
        }
        let value = if takes_value {
            inline
                .or_else(|| iter.next().map(|v| v.to_string_lossy().into_owned()))
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| format!("{flag} には値が必要です"))?
        } else {
            String::new()
        };

        match (operation, flag) {
            (_, "-h" | "--help") => return Ok(Command::Help),
            (_, "-V" | "--version") => return Ok(Command::Version),
            (_, "--dry-run") => dry_run = true,
            (Compress | Index, "--vrc-dir") => vrc_dir = true,
            (Compress | Restore, "--trash") => set_action(&mut action, OriginalFileAction::Trash)?,
            (Compress | Restore, "--delete") => {
                set_action(&mut action, OriginalFileAction::Delete)?;
            }
            (Compress | Restore, "--keep") => set_action(&mut action, OriginalFileAction::Keep)?,
            (Compress | Restore, "--no-jsonl") => write_jsonl = false,
            (Compress, "--format") => {
                compress.format = match value.to_ascii_lowercase().as_str() {
                    "webp" => OutputFormat::WebP,
                    "jxl" => OutputFormat::Jxl,
                    _ => {
                        return Err(format!(
                            "--format には webp か jxl を指定してください: {value}"
                        ));
                    }
                };
            }
            (Compress, "--quality") => {
                quality = Some(
                    value
                        .parse::<f32>()
                        .map_err(|_| format!("--quality には数値を指定してください: {value}"))?,
                );
            }
            (Compress, "--lossy") => compress.mode = CompressionMode::Lossy,
            (Compress, "--force") => compress.force = true,
            (Restore, "--strip-metadata") => restore.keep_metadata = false,
            (Restore, "--no-recycle-lookup") => restore.recycle_lookup = false,
            _ => return Err(format!("不明なオプションです: {arg}")),
        }
    }

    if paths.is_empty() && !vrc_dir {
        return Err(if operation == Restore {
            "対象のファイルまたはフォルダを指定してください".into()
        } else {
            "対象のファイルまたはフォルダ、もしくは --vrc-dir を指定してください".into()
        });
    }
    let explicit_replace = matches!(
        action,
        Some(OriginalFileAction::Trash | OriginalFileAction::Delete)
    );
    let action = action.unwrap_or(OriginalFileAction::Trash);
    Ok(match operation {
        Compress => {
            if let Some(quality) = quality {
                apply_quality(&mut compress, quality)?;
            }
            compress.original_action = action;
            compress.write_jsonl = write_jsonl;
            compress.dry_run = dry_run;
            Command::Compress {
                paths,
                vrc_dir,
                options: compress,
            }
        }
        Restore => {
            // 既存の PNG は、置換することまで明示されたときだけ書き換える。
            restore.allow_strip_existing_png = !restore.keep_metadata && explicit_replace;
            restore.original_action = action;
            restore.write_jsonl = write_jsonl;
            restore.dry_run = dry_run;
            Command::Restore {
                paths,
                options: restore,
            }
        }
        Index => Command::Index {
            paths,
            vrc_dir,
            options: IndexOptions { dry_run },
        },
    })
}

fn set_action(
    current: &mut Option<OriginalFileAction>,
    next: OriginalFileAction,
) -> Result<(), String> {
    if current.is_some_and(|action| action != next) {
        return Err("--trash / --delete / --keep は同時に指定できません".into());
    }
    *current = Some(next);
    Ok(())
}

fn apply_quality(options: &mut CompressOptions, quality: f32) -> Result<(), String> {
    if options.mode != CompressionMode::Lossy {
        return Err("--quality は --lossy と一緒に指定してください".into());
    }
    match options.format {
        OutputFormat::WebP if (1.0..=100.0).contains(&quality) => options.webp_quality = quality,
        OutputFormat::Jxl if (0.1..=15.0).contains(&quality) => options.jxl_distance = quality,
        OutputFormat::WebP => {
            return Err(format!(
                "WebP の --quality は 1 から 100 の範囲で指定してください: {quality}"
            ));
        }
        OutputFormat::Jxl => {
            return Err(format!(
                "JPEG XL の --quality (distance) は 0.1 から 15.0 の範囲で指定してください: {quality}"
            ));
        }
    }
    Ok(())
}

fn is_planned(outcome: &FileOutcome) -> bool {
    matches!(
        outcome,
        FileOutcome::Converted { .. }
            | FileOutcome::Indexed
            | FileOutcome::Skipped {
                reason: SkipReason::DryRun
            }
    )
}

fn progress_line(event: &FileProgressEvent) -> String {
    let path = event.current_path.display();
    let detail = match &event.outcome {
        FileOutcome::Converted {
            input_bytes,
            output_bytes,
            rescued_from_recycle,
        } => {
            let note = if *rescued_from_recycle {
                "、ごみ箱から無劣化復元"
            } else {
                ""
            };
            format!(
                "完了: {path} ({}{note})",
                size_change(*input_bytes, *output_bytes)
            )
        }
        FileOutcome::Indexed => format!("索引: {path}"),
        FileOutcome::Skipped {
            reason: SkipReason::DryRun,
        } => format!("予定: {path}"),
        FileOutcome::Skipped { reason } => {
            format!("スキップ: {path} ({})", skip_reason_text(*reason))
        }
        FileOutcome::Failed { message } => format!("失敗: {path} ({message})"),
    };
    format!("[{}/{}] {detail}", event.completed, event.total)
}

fn skip_reason_text(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::AlreadyTargetFormat => "変換済み",
        SkipReason::LossyInputSkipped => "非可逆圧縮済み",
        SkipReason::SizeNotReduced => "サイズが小さくならない",
        SkipReason::OutputConflict => "出力先に別のファイルがある",
        SkipReason::UnsupportedInput => "対象外の形式",
        SkipReason::DryRun => "変換予定",
    }
}

fn summary_text(operation: Operation, summary: &BatchSummary) -> String {
    if summary.total == 0 {
        return "対象のファイルはありませんでした。".into();
    }
    let (label, unit) = match operation {
        Operation::Compress | Operation::Restore => ("変換", "枚"),
        Operation::Index => ("索引に記録", "件"),
    };
    let mut lines = vec![
        String::new(),
        "処理結果".to_owned(),
        format!("  {label}: {} {unit}", format_count(summary.converted)),
    ];
    if operation == Operation::Restore {
        lines.push(format!(
            "    うちごみ箱から無劣化復元: {} 枚",
            format_count(summary.rescued_from_recycle)
        ));
    }
    lines.push(format!(
        "  スキップ: {} {unit}",
        format_count(summary.skipped)
    ));
    lines.push(format!("  失敗: {} {unit}", format_count(summary.failed)));
    if operation != Operation::Index {
        lines.push(format!(
            "  合計容量: {}",
            size_change(summary.total_input_bytes, summary.total_output_bytes)
        ));
    }
    lines.join("\n")
}

fn dry_run_text(summary: &BatchSummary, planned: usize) -> String {
    format!(
        "\n処理予定（ドライラン: ファイルは変更していません）\n  対象ファイル: {} 件\n  処理予定: {} 件\n  対象外: {} 件",
        format_count(summary.total),
        format_count(planned),
        format_count(summary.total.saturating_sub(planned))
    )
}

fn index_dry_run_text(planned: usize) -> String {
    format!(
        "対象ファイル: {} 件（ドライラン: metadata.jsonl は変更していません）",
        format_count(planned)
    )
}

pub(crate) fn error_text(error: &AppError) -> String {
    match error {
        AppError::Io(e) => format!("ファイルの読み書きに失敗しました: {e}"),
        AppError::Png(e) => format!("PNG の処理に失敗しました: {e}"),
        AppError::WebP(e) => format!("WebP の処理に失敗しました: {e}"),
        AppError::Jxl(e) => format!("JPEG XL の処理に失敗しました: {e}"),
        AppError::Metadata(e) => format!("メタデータの処理に失敗しました: {e}"),
        AppError::Verification(e) => format!("変換結果の検証に失敗しました: {e}"),
        AppError::RecycleBin(e) => format!("ごみ箱の操作に失敗しました: {e}"),
        AppError::Config(e) => format!("設定の処理に失敗しました: {e}"),
        AppError::Unsupported(e) => format!("対応していない形式です: {e}"),
        AppError::Cancelled => "処理を中止しました".into(),
    }
}

pub(crate) fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < KB * KB {
        format!("{:.1} KB", value / KB)
    } else if value < KB * KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else {
        format!("{:.2} GB", value / (KB * KB * KB))
    }
}

/// 例: `98.4 MB → 14.2 MB, -85%`
pub(crate) fn size_change(input: u64, output: u64) -> String {
    let sizes = format!("{} → {}", format_bytes(input), format_bytes(output));
    if input == 0 {
        return sizes;
    }
    let percent = ((output as f64 - input as f64) / input as f64 * 100.0).trunc() as i64;
    match percent {
        0 => format!("{sizes}, 0%"),
        _ => format!("{sizes}, {percent:+}%"),
    }
}

fn usage_error(message: &str) -> ExitCode {
    print_error(&format!(
        "エラー: {message}\n使い方は --help で確認できます。"
    ));
    ExitCode::from(EXIT_USAGE)
}

/// パイプの読み手が先に終了しても変換を続けられるよう、`println!` を使わず書き込みエラーを無視する。
fn print_line(text: &str) {
    let _ = writeln!(std::io::stdout().lock(), "{text}");
}

fn print_error(text: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    fn compress(args: &[&str]) -> (Vec<PathBuf>, bool, CompressOptions) {
        match parse(args) {
            Ok(Command::Compress {
                paths,
                vrc_dir,
                options,
            }) => (paths, vrc_dir, options),
            other => panic!("compress として解釈されない: {other:?}"),
        }
    }

    fn restore(args: &[&str]) -> (Vec<PathBuf>, RestoreOptions) {
        match parse(args) {
            Ok(Command::Restore { paths, options }) => (paths, options),
            other => panic!("restore として解釈されない: {other:?}"),
        }
    }

    #[test]
    fn help_and_version() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["help"],
            &["compress", "--help"],
            &["index", "-h"],
        ] {
            assert!(matches!(parse(args), Ok(Command::Help)), "{args:?}");
        }
        for args in [&["--version"][..], &["-V"], &["restore", "-V"]] {
            assert!(matches!(parse(args), Ok(Command::Version)), "{args:?}");
        }
    }

    #[test]
    fn compress_defaults() {
        let (paths, vrc_dir, options) = compress(&["compress", r"C:\写真\a b.png", "dir"]);
        assert_eq!(
            paths,
            [PathBuf::from(r"C:\写真\a b.png"), PathBuf::from("dir")]
        );
        assert!(!vrc_dir);
        assert_eq!(options.format, OutputFormat::WebP);
        assert_eq!(options.mode, CompressionMode::Lossless);
        assert_eq!(options.webp_quality, 85.0);
        assert_eq!(options.jxl_distance, 1.0);
        assert_eq!(options.original_action, OriginalFileAction::Trash);
        assert!(options.write_jsonl && !options.force && !options.dry_run);
    }

    #[test]
    fn compress_all_options() {
        let (paths, vrc_dir, options) = compress(&[
            "compress",
            "--quality",
            "0.5",
            "--vrc-dir",
            "--lossy",
            "--format",
            "jxl",
            "--keep",
            "--no-jsonl",
            "--force",
            "--dry-run",
        ]);
        assert!(paths.is_empty() && vrc_dir);
        assert_eq!(options.format, OutputFormat::Jxl);
        assert_eq!(options.mode, CompressionMode::Lossy);
        assert_eq!(options.jxl_distance, 0.5);
        assert_eq!(options.webp_quality, 85.0);
        assert_eq!(options.original_action, OriginalFileAction::Keep);
        assert!(!options.write_jsonl && options.force && options.dry_run);
    }

    #[test]
    fn inline_values_and_double_dash() {
        let (paths, _, options) = compress(&[
            "compress",
            "--format=WEBP",
            "--lossy",
            "--quality=92",
            "--delete",
            "--",
            "--odd.png",
        ]);
        assert_eq!(paths, [PathBuf::from("--odd.png")]);
        assert_eq!(options.webp_quality, 92.0);
        assert_eq!(options.original_action, OriginalFileAction::Delete);
    }

    #[test]
    fn restore_options() {
        let (paths, options) = restore(&["restore", "a.webp"]);
        assert_eq!(paths, [PathBuf::from("a.webp")]);
        assert_eq!(options.original_action, OriginalFileAction::Trash);
        assert!(options.keep_metadata && options.recycle_lookup && options.write_jsonl);
        assert!(!options.dry_run);

        let (_, options) = restore(&[
            "restore",
            "a.webp",
            "--strip-metadata",
            "--no-recycle-lookup",
            "--no-jsonl",
            "--dry-run",
            "--delete",
        ]);
        assert_eq!(options.original_action, OriginalFileAction::Delete);
        assert!(!options.keep_metadata && !options.recycle_lookup && !options.write_jsonl);
        assert!(options.dry_run);
    }

    #[test]
    fn existing_png_is_stripped_only_with_an_explicit_replacement() {
        for (args, expected) in [
            (&["--strip-metadata", "--trash"][..], true),
            (&["--delete", "--strip-metadata"], true),
            (&["--strip-metadata"], false),
            (&["--strip-metadata", "--keep"], false),
            (&["--trash"], false),
            (&["--delete"], false),
        ] {
            let args = [&["restore", "a.png"], args].concat();
            let (_, options) = restore(&args);
            assert_eq!(options.allow_strip_existing_png, expected, "{args:?}");
        }
    }

    #[test]
    fn paths_that_are_not_valid_unicode_are_preserved() {
        use std::os::windows::ffi::OsStringExt;
        let path = OsString::from_wide(&[0x61, 0xd800, 0x62]);
        for args in [
            vec!["restore".into(), path.clone()],
            vec!["restore".into(), "--".into(), path.clone()],
        ] {
            match parse_args(&args) {
                Ok(Command::Restore { paths, .. }) => assert_eq!(paths, [PathBuf::from(&path)]),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn launch_mode_opens_the_gui_only_for_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.png");
        std::fs::write(&file, b"").unwrap();
        let (dir, file) = (dir.path().as_os_str(), file.as_os_str());
        let missing = PathBuf::from(dir).join("missing.png");
        let mode = |args: &[&OsStr]| {
            launch_mode(&args.iter().map(|a| a.to_os_string()).collect::<Vec<_>>())
        };

        assert_eq!(mode(&[]), LaunchMode::Gui(Vec::new()));
        assert_eq!(
            mode(&[file, dir]),
            LaunchMode::Gui(vec![file.into(), dir.into()])
        );
        let text = OsStr::new;
        for args in [
            &[text("compress"), file][..],
            &[text("help")],
            &[text("--version")],
            &[text("compres"), text("--vrc-dir")],
            &[text("compres"), file],
            &[file, text("--lossy")],
            &[file, missing.as_os_str()],
            &[missing.as_os_str()],
            &[text("")],
        ] {
            assert_eq!(mode(args), LaunchMode::Cli, "{args:?}");
        }
        assert_eq!(
            run_cli_os(&["compres".into(), "--vrc-dir".into()]),
            ExitCode::from(EXIT_USAGE)
        );
    }

    #[test]
    fn index_dry_run_reports_only_the_count() {
        assert_eq!(
            index_dry_run_text(1234),
            "対象ファイル: 1,234 件（ドライラン: metadata.jsonl は変更していません）"
        );
    }

    #[test]
    fn index_options() {
        match parse(&["index", "--vrc-dir", "--dry-run"]) {
            Ok(Command::Index {
                paths,
                vrc_dir,
                options,
            }) => assert!(paths.is_empty() && vrc_dir && options.dry_run),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        for args in [
            &["unknown"][..],
            &["--unknown"],
            &["compress"],
            &["restore"],
            &["index"],
            &["compress", ""],
            &["compress", "a", "--unknown"],
            &["compress", "a", "--force=1"],
            &["compress", "a", "--format"],
            &["compress", "a", "--format", "png"],
            &["compress", "a", "--format", "--lossy"],
            &["compress", "a", "--quality", "80"],
            &["compress", "a", "--lossy", "--quality", "abc"],
            &["compress", "a", "--lossy", "--quality", "NaN"],
            &["compress", "a", "--lossy", "--quality", "0"],
            &["compress", "a", "--lossy", "--quality", "-5"],
            &["compress", "a", "--lossy", "--quality", "101"],
            &[
                "compress",
                "a",
                "--lossy",
                "--format",
                "jxl",
                "--quality",
                "85",
            ],
            &["compress", "a", "--trash", "--keep"],
            &["compress", "a", "--strip-metadata"],
            &["restore", "a", "--vrc-dir"],
            &["restore", "a", "--format", "webp"],
            &["index", "a", "--keep"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn nonexistent_path_is_an_error() {
        let args = ["compress", "Z:/no/such/path.png"].map(String::from);
        assert_eq!(run_cli(&args), ExitCode::from(EXIT_USAGE));
    }

    #[test]
    fn number_formatting() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(2566), "2,566");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(103_179_878), "98.4 MB");
        assert_eq!(format_bytes(10_651_518_894), "9.92 GB");
        assert_eq!(
            size_change(103_179_878, 14_889_779),
            "98.4 MB → 14.2 MB, -85%"
        );
        assert_eq!(size_change(1024, 2048), "1.0 KB → 2.0 KB, +100%");
        assert_eq!(size_change(0, 0), "0 B → 0 B");
    }

    #[test]
    fn restore_summary_reports_recycle_bin_recovery() {
        let summary = BatchSummary {
            total: 6,
            converted: 3,
            rescued_from_recycle: 2,
            skipped: 2,
            failed: 1,
            total_input_bytes: 1024,
            total_output_bytes: 4096,
            ..BatchSummary::default()
        };
        let text = summary_text(Operation::Restore, &summary);
        for expected in [
            "変換: 3 枚",
            "うちごみ箱から無劣化復元: 2 枚",
            "スキップ: 2 枚",
            "失敗: 1 枚",
            "1.0 KB → 4.0 KB, +300%",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!summary_text(Operation::Compress, &summary).contains("ごみ箱"));
    }
}
