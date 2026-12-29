use crate::{
    formats, metadata,
    recycle_bin::{self, Catalog, MatchedPair},
    types::*,
};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Condvar, Mutex, atomic::Ordering},
};
use windows_sys::Win32::{
    Foundation::FILETIME,
    Storage::FileSystem::{
        FILE_SHARE_READ, GetFileTime, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        MoveFileExW, SetFileTime,
    },
};

fn extension(p: &Path) -> String {
    p.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

pub(crate) fn check_cancel(cancel: Option<&CancelFlag>) -> AppResult<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(AppError::Cancelled);
    }
    Ok(())
}

fn enumerate(
    inputs: &[PathBuf],
    cancel: Option<&CancelFlag>,
    warnings: &mut Vec<(PathBuf, String)>,
) -> AppResult<Vec<PathBuf>> {
    check_cancel(cancel)?;
    let mut files = BTreeMap::new();
    for input in inputs {
        check_cancel(cancel)?;
        for item in walkdir::WalkDir::new(input)
            .follow_root_links(true)
            .follow_links(false)
        {
            check_cancel(cancel)?;
            let ent = match item {
                Ok(ent) => ent,
                Err(e) if e.depth() > 0 => {
                    warnings.push((e.path().unwrap_or(input).to_owned(), e.to_string()));
                    continue;
                }
                Err(e) => return Err(io::Error::from(e).into()),
            };
            let path = ent.path();
            if !ent.file_type().is_file()
                || !matches!(extension(path).as_str(), "png" | "webp" | "jxl")
                || matches!(
                    extension(&path.with_extension("")).as_str(),
                    "original" | "vrc-original"
                )
            {
                continue;
            }
            let p = std::path::absolute(path)?;
            files.entry(p.to_string_lossy().to_lowercase()).or_insert(p);
        }
    }
    check_cancel(cancel)?;
    Ok(files.into_values().collect())
}

pub fn collect_input_files(inputs: &[PathBuf]) -> AppResult<Vec<PathBuf>> {
    let mut warnings = Vec::new();
    let files = enumerate(inputs, None, &mut warnings)?;
    report_warnings(warnings);
    Ok(files)
}

fn report_warnings(warnings: Vec<(PathBuf, String)>) {
    for (path, message) in warnings {
        eprintln!("警告: {}: {message}", path.display());
    }
}

pub fn scan_uncompressed_pngs(root: &Path) -> AppResult<ScanResult> {
    scan_uncompressed_pngs_cancellable(root, None)
}

pub fn scan_uncompressed_pngs_cancellable(
    root: &Path,
    cancel: Option<CancelFlag>,
) -> AppResult<ScanResult> {
    let mut warnings = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0;
    for path in enumerate(&[root.to_owned()], cancel.as_ref(), &mut warnings)? {
        check_cancel(cancel.as_ref())?;
        if extension(&path) == "png" {
            match fs::metadata(&path) {
                Ok(m) => {
                    total_bytes += m.len();
                    files.push(path);
                }
                Err(e) => warnings.push((path, e.to_string())),
            }
        }
    }
    report_warnings(warnings);
    check_cancel(cancel.as_ref())?;
    Ok(ScanResult { files, total_bytes })
}

/// 変換時と同じ規則で重複とバックアップを除き、拡張子別に候補を集計する。
/// 明示された入力を列挙できなければ変換時と同様にエラーとし、配下の失敗は警告として返す。
pub fn count_input_files_cancellable(
    inputs: &[PathBuf],
    cancel: Option<CancelFlag>,
) -> AppResult<DragFileCounts> {
    let mut warnings = Vec::new();
    let mut counts = DragFileCounts::default();
    for path in enumerate(inputs, cancel.as_ref(), &mut warnings)? {
        check_cancel(cancel.as_ref())?;
        match extension(&path).as_str() {
            "png" => counts.png += 1,
            "webp" => counts.webp += 1,
            "jxl" => counts.jxl += 1,
            _ => {}
        }
    }
    counts.warning_count = warnings.len();
    check_cancel(cancel.as_ref())?;
    Ok(counts)
}

/// ルートを開けない場合はエラー。配下の一部を読めない場合は集計済みの結果と警告件数を返す。
pub fn scan_uncompressed_pngs_by_folder(
    root: &Path,
    cancel: Option<CancelFlag>,
) -> AppResult<FolderScanSummary> {
    check_cancel(cancel.as_ref())?;
    let abs_root = std::path::absolute(root)?;
    if !fs::metadata(&abs_root)?.is_dir() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
    }
    let mut warnings = Vec::new();
    let mut by_folder: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let mut metadata_errors = 0;
    for path in enumerate(
        std::slice::from_ref(&abs_root),
        cancel.as_ref(),
        &mut warnings,
    )? {
        check_cancel(cancel.as_ref())?;
        if extension(&path) != "png" {
            continue;
        }
        let bytes = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => {
                metadata_errors += 1;
                continue;
            }
        };
        let rel = path
            .parent()
            .and_then(|parent| parent.strip_prefix(&abs_root).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let entry = by_folder.entry(rel).or_default();
        entry.0 += 1;
        entry.1 += bytes;
        total_files += 1;
        total_bytes += bytes;
    }
    check_cancel(cancel.as_ref())?;
    // BTreeMap を逆順にたどると新しい月が先頭、ルート直下（空文字列）が末尾になる。
    let mut folders = Vec::with_capacity(by_folder.len());
    for (relative_path, (count, total_bytes)) in by_folder.into_iter().rev() {
        check_cancel(cancel.as_ref())?;
        folders.push(FolderSummary {
            relative_path,
            count,
            total_bytes,
        });
    }
    check_cancel(cancel.as_ref())?;
    Ok(FolderScanSummary {
        root: abs_root,
        total_files,
        total_bytes,
        folders,
        warning_count: warnings.len() + metadata_errors,
    })
}

#[derive(Clone, Copy)]
enum Task<'a> {
    Compress(&'a CompressOptions),
    Restore(&'a RestoreOptions),
    Index(&'a IndexOptions),
}

impl Task<'_> {
    fn action(self) -> OriginalFileAction {
        match self {
            Self::Compress(o) => o.original_action,
            Self::Restore(o) => o.original_action,
            Self::Index(_) => OriginalFileAction::Keep,
        }
    }
    fn write_jsonl(self) -> bool {
        match self {
            Self::Compress(o) => o.write_jsonl,
            Self::Restore(o) => o.write_jsonl,
            Self::Index(_) => true,
        }
    }
    fn dry_run(self) -> bool {
        match self {
            Self::Compress(o) => o.dry_run,
            Self::Restore(o) => o.dry_run,
            Self::Index(o) => o.dry_run,
        }
    }
    fn strips_png(self) -> bool {
        matches!(self, Self::Restore(o) if !o.keep_metadata && o.allow_strip_existing_png
            && o.original_action != OriginalFileAction::Keep)
    }

    fn destination(self, p: &Path, kind: ImageEncodingKind) -> Result<PathBuf, SkipReason> {
        let ext = match self {
            Self::Compress(o) => {
                if kind.is_lossy() {
                    return Err(SkipReason::LossyInputSkipped);
                }
                if o.mode == CompressionMode::Lossless && kind.format_str() == o.format.extension()
                {
                    return Err(SkipReason::AlreadyTargetFormat);
                }
                o.format.extension()
            }
            Self::Restore(_) => "png",
            Self::Index(_) => return Ok(p.to_owned()),
        };
        if kind.format_str() == ext {
            Ok(p.to_owned())
        } else {
            Ok(p.with_extension(ext))
        }
    }
}

fn copy_times(from: &File, to: &File) -> AppResult<()> {
    let mut created = FILETIME::default();
    let mut written = FILETIME::default();
    unsafe {
        if GetFileTime(from.as_raw_handle(), &mut created, null_mut(), &mut written) == 0
            || SetFileTime(to.as_raw_handle(), &created, null(), &written) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn move_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::path::{Component, Prefix};
    let path = std::path::absolute(path)?;
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.len() >= windows_sys::Win32::Foundation::MAX_PATH as usize
        && let Some(Component::Prefix(prefix)) = path.components().next()
    {
        match prefix.kind() {
            Prefix::Disk(_) => {
                wide.splice(..0, r"\\?\".encode_utf16());
            }
            Prefix::UNC(..) => {
                wide.splice(..2, r"\\?\UNC\".encode_utf16());
            }
            _ => {}
        }
    }
    wide.push(0);
    Ok(wide)
}

struct Staged {
    path: PathBuf,
    writer: Option<File>,
}
impl Drop for Staged {
    fn drop(&mut self) {
        self.writer.take();
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Staged {
    fn create(dest: &Path, bytes: &[u8]) -> AppResult<Self> {
        let (path, file) = metadata::create_temp(dest)?;
        let mut stage = Self {
            path,
            writer: Some(file),
        };
        let file = stage.writer.as_mut().unwrap();
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(stage)
    }

    fn commit(mut self, file: File, dest: &Path, replace: bool) -> AppResult<()> {
        let tmp = self.writer.take().unwrap();
        copy_times(&file, &tmp)?;
        drop(tmp);
        drop(file);
        let from = move_path(&self.path)?;
        let to = move_path(dest)?;
        let flags = MOVEFILE_WRITE_THROUGH
            | if replace {
                MOVEFILE_REPLACE_EXISTING
            } else {
                0
            };
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        self.path.clear();
        Ok(())
    }
}

fn verify(
    dest: &Path,
    temp: &Path,
    img: &DecodedImage,
    m: &ImageMetadata,
    lossy: bool,
    keep: bool,
) -> AppResult<(ImageEncodingKind, String)> {
    let bytes = fs::read(temp)?;
    let (actual, mut meta, kind) =
        formats::decode_bytes(dest, &bytes).map_err(|e| AppError::Verification(e.to_string()))?;
    if kind.is_lossy() != lossy
        || (actual.width, actual.height, actual.has_alpha) != (img.width, img.height, img.has_alpha)
        || (!lossy && actual.rgba != img.rgba)
    {
        return Err(AppError::Verification(
            "Image data or encoding changed".into(),
        ));
    }
    if keep && kind == ImageEncodingKind::Png {
        meta.orig_sha256.clone_from(&m.orig_sha256)
    }
    if (keep && meta != *m) || (!keep && meta != ImageMetadata::default()) {
        return Err(AppError::Verification("Metadata mismatch".into()));
    }
    Ok((kind, metadata::sha256(&bytes)))
}

struct Cleanup {
    source: PathBuf,
    input_hash: String,
    dest: PathBuf,
    output_hash: String,
    rescued: Option<MatchedPair>,
}

impl Cleanup {
    fn check(&self) -> AppResult<()> {
        for (p, hash) in [
            (&self.source, &self.input_hash),
            (&self.dest, &self.output_hash),
        ] {
            if !fs::symlink_metadata(p)?.is_file() || metadata::sha256(&fs::read(p)?) != *hash {
                return Err(AppError::Verification(format!(
                    "File changed after conversion: {}",
                    p.display()
                )));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Pending {
    record: Option<MetadataJsonlRecord>,
    cleanup: Option<Cleanup>,
}
type Work = (FileOutcome, Pending);
fn skip(reason: SkipReason) -> Work {
    (FileOutcome::Skipped { reason }, Pending::default())
}

#[derive(Default)]
struct Lookup {
    drives: HashMap<PathBuf, Catalog>,
    hashes: HashMap<PathBuf, String>,
}

fn drive(path: &Path) -> PathBuf {
    path.ancestors().last().unwrap().to_owned()
}

fn backup_name(path: &Path, action: OriginalFileAction) -> PathBuf {
    let mut name = path.file_stem().unwrap().to_owned();
    name.push(if action == OriginalFileAction::Keep {
        ".original."
    } else {
        ".vrc-original."
    });
    name.push(path.extension().unwrap());
    path.with_file_name(name)
}

fn backup_source(path: &Path, dest: &Path, source: &mut File, hash: &str) -> AppResult<()> {
    if fs::hard_link(path, dest).is_ok() {
        return Ok(());
    }
    copy_backup(source, dest, hash)
}

fn copy_backup(source: &mut File, dest: &Path, hash: &str) -> AppResult<()> {
    use std::io::Seek;
    source.rewind()?;
    // create_new prevents overwriting a backup created after the conflict check.
    let file = File::options()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ)
        .open(dest)?;
    let mut backup = Staged {
        path: dest.to_owned(),
        writer: Some(file),
    };
    let file = backup.writer.as_mut().unwrap();
    io::copy(source, file)?;
    file.sync_all()?;
    if metadata::sha256(&fs::read(dest)?) != hash {
        return Err(AppError::Verification("Backup hash mismatch".into()));
    }
    copy_times(source, file)?;
    backup.path.clear();
    Ok(())
}

const PIXEL_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Default)]
struct PixelGate {
    used: Mutex<u64>,
    available: Condvar,
}

struct Permit<'a>(&'a PixelGate, u64);

impl PixelGate {
    fn acquire(&self, pixels: u64) -> Permit<'_> {
        // An oversized image can still run when it owns the entire budget.
        let cost = pixels.min(PIXEL_LIMIT);
        let mut used = self.used.lock().unwrap();
        while *used + cost > PIXEL_LIMIT {
            used = self.available.wait(used).unwrap();
        }
        *used += cost;
        Permit(self, cost)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap() -= self.1;
        self.0.available.notify_all();
    }
}

fn process(
    path: &Path,
    task: Task,
    lookup: &Lookup,
    gate: &PixelGate,
    cancel: Option<&CancelFlag>,
) -> AppResult<Work> {
    if matches!(task, Task::Restore(_)) && extension(path) == "png" && !task.strips_png() {
        return Ok(skip(SkipReason::AlreadyTargetFormat));
    }
    let mut source = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let modified = source.metadata()?.modified()?;
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes)?;
    let input_bytes = bytes.len() as u64;
    let mut header = formats::header(path, &bytes)?;
    let kind = header.kind;
    if task.strips_png()
        && kind == ImageEncodingKind::Png
        && header.metadata == ImageMetadata::default()
    {
        return Ok(skip(SkipReason::AlreadyTargetFormat));
    }
    let dest = match task.destination(path, kind) {
        Err(reason) => return Ok(skip(reason)),
        Ok(p) => p,
    };
    let same = path == dest;
    if !same && dest.try_exists()? {
        return Ok(skip(SkipReason::OutputConflict));
    }
    let action = task.action();
    let backup = (same && !matches!(task, Task::Index(_))).then(|| backup_name(path, action));
    if let Some(p) = &backup
        && p.try_exists()?
    {
        return Ok(skip(SkipReason::OutputConflict));
    }
    if task.dry_run() {
        return Ok(skip(SkipReason::DryRun));
    }
    let input_hash = metadata::sha256(&bytes);
    if kind == ImageEncodingKind::Png {
        header.metadata.orig_sha256 = Some(input_hash.clone())
    }
    if matches!(task, Task::Index(_)) {
        let record = metadata::record(
            path,
            kind,
            (header.width, header.height),
            &header.metadata,
            modified,
            input_bytes,
            input_bytes,
        );
        return Ok((
            FileOutcome::Indexed,
            Pending {
                record: Some(record),
                ..Default::default()
            },
        ));
    }
    let _permit = gate.acquire(u64::from(header.width) * u64::from(header.height));
    let mut img = formats::decode_pixels(&header, &bytes)?;
    let mut m = header.metadata;
    drop(bytes);
    let mut pending = Pending::default();
    let mut rescued = false;
    let mut pair = None;
    let mut raw_png = None;
    if let Task::Restore(o) = task
        && o.recycle_lookup
        && kind != ImageEncodingKind::Png
    {
        let hash = m.orig_sha256.as_deref().or_else(|| {
            lookup
                .hashes
                .get(&path.with_extension(""))
                .map(String::as_str)
        });
        if let Some(catalog) = lookup.drives.get(&drive(path))
            && let Some(r) = catalog.rescue(path, &img, kind, hash, cancel)?
        {
            img = r.image;
            let orig_sha256 = hash
                .map(str::to_owned)
                .or_else(|| r.original_png.as_deref().map(metadata::sha256));
            m = r.metadata;
            if m.orig_sha256.is_none() {
                m.orig_sha256 = orig_sha256
            }
            raw_png = r.original_png;
            rescued = true;
            if action == OriginalFileAction::Trash {
                pair = Some(r.candidate)
            }
        }
    }
    let keep = !matches!(task,Task::Restore(o) if !o.keep_metadata);
    let lossy = matches!(task,Task::Compress(o) if o.mode==CompressionMode::Lossy);
    let encoded = match task {
        Task::Compress(o) => formats::encode_image(&img, &m, o)?,
        Task::Restore(_) => match raw_png {
            Some(b) if keep => b,
            _ => formats::png_codec::encode(&img, &m, keep)?,
        },
        Task::Index(_) => unreachable!(),
    };
    let stage = Staged::create(&dest, &encoded)?;
    drop(encoded);
    let output_bytes = fs::metadata(&stage.path)?.len();
    if matches!(task,Task::Compress(o) if !o.force && output_bytes>=input_bytes) {
        return Ok(skip(SkipReason::SizeNotReduced));
    }
    let (output_kind, output_hash) = verify(&dest, &stage.path, &img, &m, lossy, keep)?;
    if task.write_jsonl() {
        let mut row = metadata::record(
            &dest,
            output_kind,
            (img.width, img.height),
            &m,
            modified,
            input_bytes,
            output_bytes,
        );
        if kind.is_lossy() && !rescued {
            row.mode = "restored_from_lossy".into()
        }
        pending.record = Some(row);
    }
    if let Some(p) = &backup {
        // A same-name replacement would otherwise unlink the source before the Shell batch.
        backup_source(path, p, &mut source, &input_hash)?;
    }
    if let Err(e) = stage.commit(source, &dest, same) {
        if let Some(p) = &backup {
            let _ = fs::remove_file(p);
        }
        if matches!(&e,AppError::Io(io) if io.kind()==io::ErrorKind::AlreadyExists) {
            return Ok(skip(SkipReason::OutputConflict));
        }
        return Err(e);
    }
    if action != OriginalFileAction::Keep {
        pending.cleanup = Some(Cleanup {
            source: backup.unwrap_or_else(|| path.to_owned()),
            input_hash,
            dest,
            output_hash,
            rescued: pair,
        });
    }
    Ok((
        FileOutcome::Converted {
            input_bytes,
            output_bytes,
            rescued_from_recycle: rescued,
        },
        pending,
    ))
}
#[derive(Default)]
struct Batch {
    summary: BatchSummary,
    records: Vec<(MetadataJsonlRecord, bool)>,
    originals: Vec<Cleanup>,
}

impl Batch {
    fn accept(
        &mut self,
        path: &Path,
        result: AppResult<Work>,
        progress: &Option<ProgressCallback>,
    ) {
        let s = &mut self.summary;
        let outcome = match result {
            Ok((outcome, pending)) => {
                if let Some(r) = pending.record {
                    let rescued = matches!(
                        outcome,
                        FileOutcome::Converted {
                            rescued_from_recycle: true,
                            ..
                        }
                    );
                    self.records.push((r, rescued));
                }
                self.originals.extend(pending.cleanup);
                outcome
            }
            Err(AppError::Unsupported(message)) => {
                s.warnings.push((path.to_owned(), message));
                FileOutcome::Skipped {
                    reason: SkipReason::UnsupportedInput,
                }
            }
            Err(e) => FileOutcome::Failed {
                message: e.to_string(),
            },
        };
        match &outcome {
            FileOutcome::Converted {
                input_bytes,
                output_bytes,
                rescued_from_recycle,
            } => {
                s.converted += 1;
                s.rescued_from_recycle += usize::from(*rescued_from_recycle);
                s.total_input_bytes += input_bytes;
                s.total_output_bytes += output_bytes;
            }
            FileOutcome::Indexed => s.converted += 1,
            FileOutcome::Skipped { reason } => {
                s.skipped += 1;
                if *reason == SkipReason::OutputConflict {
                    s.warnings
                        .push((path.to_owned(), "出力先または退避先が既に存在します".into()))
                }
            }
            FileOutcome::Failed { message } => {
                s.failed += 1;
                s.errors.push((path.to_owned(), message.clone()))
            }
        }
        if let Some(callback) = progress {
            callback(FileProgressEvent {
                completed: s.converted + s.skipped + s.failed,
                total: s.total,
                current_path: path.to_owned(),
                outcome,
                total_input_bytes: s.total_input_bytes,
                total_output_bytes: s.total_output_bytes,
            });
        }
    }

    fn flush(&mut self, dir: &Path, action: OriginalFileAction) {
        let s = &mut self.summary;
        let records = std::mem::take(&mut self.records);
        let originals = std::mem::take(&mut self.originals);
        if !records.is_empty()
            && let Err(e) =
                metadata::upsert_updates(dir, records.iter().map(|(r, rescued)| (r, *rescued)))
        {
            s.errors.push((dir.join("metadata.jsonl"), e.to_string()));
            return;
        }
        let mut trash = Vec::new();
        for item in originals {
            if let Err(e) = item.check() {
                s.errors.push((item.source, e.to_string()));
                continue;
            }
            match action {
                OriginalFileAction::Trash => trash.push(item),
                OriginalFileAction::Delete => {
                    if let Err(e) = fs::remove_file(&item.source) {
                        s.errors.push((item.source, e.to_string()));
                    }
                }
                OriginalFileAction::Keep => {}
            }
        }
        let paths: Vec<_> = trash.iter().map(|item| item.source.clone()).collect();
        for (item, result) in trash.into_iter().zip(recycle_bin::recycle_each(&paths)) {
            if let Err(e) = result {
                s.errors.push((item.source, e.to_string()));
            } else if let Some(pair) = item.rescued
                && let Err(e) = pair.remove_pair()
            {
                s.warnings.push((pair.path().to_owned(), e.to_string()));
            }
        }
    }
}

type ScanCatalog = fn(&Path, Option<&CancelFlag>) -> AppResult<Catalog>;

impl Lookup {
    fn prepare(
        &mut self,
        path: &Path,
        s: &mut BatchSummary,
        cancel: Option<&CancelFlag>,
        scan: ScanCatalog,
    ) -> AppResult<()> {
        let vol = drive(path);
        if let std::collections::hash_map::Entry::Vacant(entry) = self.drives.entry(vol.clone()) {
            let catalog = match scan(path, cancel) {
                Ok(c) => c,
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(e) => {
                    s.warnings.push((vol, e.to_string()));
                    Catalog::default()
                }
            };
            entry.insert(catalog);
        }
        let dir = path.parent().unwrap();
        self.hashes.clear();
        match metadata::load_records(dir) {
            Ok(rows) => {
                for r in rows.into_values() {
                    check_cancel(cancel)?;
                    if let Some(h) = r.orig_sha256 {
                        self.hashes.insert(dir.join(r.stem), h);
                    }
                }
            }
            Err(e) => s.warnings.push((dir.to_owned(), e.to_string())),
        }
        check_cancel(cancel)
    }
}

fn run(
    inputs: &[PathBuf],
    task: Task,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
    scan: ScanCatalog,
) -> AppResult<BatchSummary> {
    let cancel = cancel.as_ref();
    let mut batch = Batch::default();
    let files = enumerate(inputs, cancel, &mut batch.summary.warnings)?;
    batch.summary.total = files.len();
    if files.is_empty() {
        return Ok(batch.summary);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
        .min(files.len());
    let mut dirs = BTreeMap::<PathBuf, Vec<PathBuf>>::new();
    for p in files {
        check_cancel(cancel)?;
        dirs.entry(p.parent().unwrap().to_owned())
            .or_default()
            .push(p);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(io::Error::other)?;
    let gate = PixelGate::default();
    let mut lookup = Lookup::default();
    for (dir, paths) in dirs {
        if matches!(task, Task::Restore(o) if o.recycle_lookup && !o.dry_run)
            && let Some(path) = paths.iter().find(|p| extension(p) != "png")
        {
            lookup.prepare(path, &mut batch.summary, cancel, scan)?;
        }
        for chunk in paths.chunks(200) {
            // Equal stems can target the same output and JSONL row.
            let mut groups = BTreeMap::<String, Vec<&Path>>::new();
            for path in chunk {
                groups
                    .entry(path.file_stem().unwrap().to_string_lossy().to_lowercase())
                    .or_default()
                    .push(path);
            }
            let pending = Mutex::new(&mut batch);
            let result = pool.install(|| {
                groups.into_par_iter().try_for_each(|(_, group)| {
                    for path in group {
                        if check_cancel(cancel).is_err() {
                            break;
                        }
                        let result = process(path, task, &lookup, &gate, cancel);
                        if matches!(result, Err(AppError::Cancelled)) {
                            return Err(AppError::Cancelled);
                        }
                        pending.lock().unwrap().accept(path, result, &progress);
                    }
                    Ok(())
                })
            });
            batch.flush(&dir, task.action());
            result?;
            if check_cancel(cancel).is_err() {
                return Ok(batch.summary);
            }
        }
    }
    Ok(batch.summary)
}

pub fn run_compress(
    inputs: &[PathBuf],
    options: &CompressOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(
        inputs,
        Task::Compress(options),
        progress,
        cancel,
        Catalog::scan,
    )
}

pub fn run_restore(
    inputs: &[PathBuf],
    options: &RestoreOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(
        inputs,
        Task::Restore(options),
        progress,
        cancel,
        Catalog::scan,
    )
}

pub fn run_index(
    inputs: &[PathBuf],
    options: &IndexOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(
        inputs,
        Task::Index(options),
        progress,
        cancel,
        Catalog::scan,
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_pixel_changes_missing_metadata_and_corrupt_staged_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("x.png");
        let mut img = DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![123, 45, 67, 0],
            has_alpha: true,
        };
        let metadata = ImageMetadata {
            xmp: Some(b"<xmp/>".to_vec()),
            ..Default::default()
        };
        let bytes = formats::png_codec::encode(&img, &metadata, false).unwrap();
        fs::write(&dest, &bytes).unwrap();
        let stage = Staged::create(&dest, &bytes).unwrap();
        let check = |img: &DecodedImage, keep| {
            assert!(matches!(
                verify(&dest, &stage.path, img, &metadata, false, keep),
                Err(AppError::Verification(_))
            ))
        };
        check(&img, true);
        img.rgba[0] = 0;
        check(&img, false);
        assert!(fs::write(&stage.path, b"truncated").is_err());
        drop(stage);
        let stage = Staged::create(&dest, b"truncated").unwrap();
        assert!(matches!(
            verify(&dest, &stage.path, &img, &metadata, false, false),
            Err(AppError::Verification(_))
        ));
        let temp = stage.path.clone();
        drop(stage);
        assert!(!temp.exists());
        assert_eq!(fs::read(dest).unwrap(), bytes);
    }

    #[test]
    fn verified_copy_fallback_preserves_existing_backup_and_discards_bad_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("backup");
        let data = b"original bytes";
        fs::write(&src, data).unwrap();
        let mut source = File::open(&src).unwrap();
        assert!(matches!(
            copy_backup(&mut source, &dst, "wrong"),
            Err(AppError::Verification(_))
        ));
        assert!(!dst.exists());
        copy_backup(&mut source, &dst, &metadata::sha256(data)).unwrap();
        assert!(copy_backup(&mut source, &dst, "wrong").is_err());
        assert_eq!(fs::read(&dst).unwrap(), data);
    }

    #[test]
    fn mock_restore_rejects_edited_lossless_and_unrelated_lossy_despite_matching_hash() {
        use crate::recycle_bin::tests::add;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("test.webp");
        let dst = dir.join("test.png");
        let bin = dir.join("bin");
        fs::create_dir(&bin).unwrap();
        let original = DecodedImage {
            width: 32,
            height: 32,
            rgba: [60, 80, 100, 255].repeat(1024),
            has_alpha: false,
        };
        let meta = ImageMetadata {
            xmp: Some(b"<xmp/>".to_vec()),
            ..Default::default()
        };
        let bytes = formats::png_codec::encode(&original, &meta, true).unwrap();
        add(&bin, "test.png", &dst, &bytes, 1);
        let current = ImageMetadata {
            orig_sha256: Some(metadata::sha256(&bytes)),
            ..Default::default()
        };
        let opts = RestoreOptions {
            original_action: OriginalFileAction::Keep,
            ..Default::default()
        };
        let restore = |img: &DecodedImage, lossless| {
            let encoded = formats::webp_codec::encode(img, &current, lossless, 90.).unwrap();
            fs::write(&src, encoded).unwrap();
            let summary = run(
                std::slice::from_ref(&src),
                Task::Restore(&opts),
                None,
                None,
                |target, cancel| Catalog::scan_dir(&target.parent().unwrap().join("bin"), cancel),
            )
            .unwrap();
            assert!(summary.errors.is_empty(), "{summary:?}");
            assert_eq!(summary.converted, 1);
            assert!(
                src.exists() && bin.join("$Itest.png").exists() && bin.join("$Rtest.png").exists()
            );
            summary.rescued_from_recycle
        };
        let mut edited = original.clone();
        edited.rgba[0] += 1;
        assert_eq!(
            recycle_bin::compute_thumbnail_16x16(&edited),
            recycle_bin::compute_thumbnail_16x16(&original)
        );
        assert_eq!(restore(&edited, true), 0);
        assert_eq!(formats::decode_image(&dst).unwrap().0, edited);
        fs::remove_file(&dst).unwrap();

        edited.rgba.fill(255);
        assert_eq!(restore(&edited, false), 0);
        assert_eq!(
            formats::decode_image(&dst).unwrap().0,
            formats::decode_image(&src).unwrap().0
        );
        assert_eq!(
            metadata::load_records(dir).unwrap()["test"].mode,
            "restored_from_lossy"
        );
        fs::remove_file(&dst).unwrap();

        assert_eq!(restore(&original, false), 1);
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        assert_eq!(
            metadata::load_records(dir).unwrap()["test"].mode,
            "lossless"
        );
    }

    #[test]
    fn cancelled_catalog_is_not_treated_as_a_missing_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.webp");
        fs::write(&path, []).unwrap();
        let result = run(
            &[path],
            Task::Restore(&RestoreOptions::default()),
            None,
            None,
            |_, _| Err(AppError::Cancelled),
        );
        assert!(matches!(result, Err(AppError::Cancelled)));
    }

    #[test]
    fn long_unc_paths_keep_server_and_share() {
        let path = format!(
            r"\\server\share\{}\{}\photo.png",
            "x".repeat(150),
            "y".repeat(120)
        );
        let wide = move_path(Path::new(&path)).unwrap();
        assert_eq!(
            String::from_utf16(&wide[..wide.len() - 1]).unwrap(),
            format!(r"\\?\UNC\{}", &path[2..])
        );
    }

    #[test]
    fn oversized_image_uses_entire_pixel_budget() {
        let gate = PixelGate::default();
        let permit = gate.acquire(PIXEL_LIMIT + 1);
        assert_eq!(*gate.used.lock().unwrap(), PIXEL_LIMIT);
        drop(permit);
        let _a = gate.acquire(10_000);
        let _b = gate.acquire(20_000);
        assert_eq!(*gate.used.lock().unwrap(), 30_000);
    }
}
