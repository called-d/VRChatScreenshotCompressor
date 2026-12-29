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
    sync::{Mutex, atomic::Ordering},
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

pub fn collect_input_files(inputs: &[PathBuf]) -> AppResult<Vec<PathBuf>> {
    let mut files = BTreeMap::new();
    for input in inputs {
        for item in walkdir::WalkDir::new(input).follow_root_links(false) {
            let ent = item.map_err(io::Error::from)?;
            if ent.file_type().is_file()
                && matches!(extension(ent.path()).as_str(), "png" | "webp" | "jxl")
            {
                let p = std::path::absolute(ent.path())?;
                files.entry(p.to_string_lossy().to_lowercase()).or_insert(p);
            }
        }
    }
    Ok(files.into_values().collect())
}

pub fn scan_uncompressed_pngs(root: &Path) -> AppResult<ScanResult> {
    let files: Vec<_> = collect_input_files(&[root.to_owned()])?
        .into_iter()
        .filter(|p| extension(p) == "png")
        .collect();
    let mut total_bytes = 0;
    for p in &files {
        total_bytes += fs::metadata(p)?.len()
    }
    Ok(ScanResult { files, total_bytes })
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
            Self::Restore(o) => {
                if kind == ImageEncodingKind::Png
                    && (o.keep_metadata || o.original_action == OriginalFileAction::Keep)
                {
                    return Err(SkipReason::AlreadyTargetFormat);
                }
                "png"
            }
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
        let mut name = dest.as_os_str().to_owned();
        name.push(".tmp");
        let file = File::options()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(&name)?;
        let mut stage = Self {
            path: name.into(),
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
        let wide = |p: &Path| {
            p.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let flags = MOVEFILE_WRITE_THROUGH
            | if replace {
                MOVEFILE_REPLACE_EXISTING
            } else {
                0
            };
        if unsafe { MoveFileExW(wide(&self.path).as_ptr(), wide(dest).as_ptr(), flags) } == 0 {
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

fn process(path: &Path, task: Task, lookup: &Lookup) -> AppResult<Work> {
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
    let dest = match task.destination(path, kind) {
        Err(reason) => return Ok(skip(reason)),
        Ok(p) => p,
    };
    let same = path == dest;
    if !same && dest.try_exists()? {
        return Ok(skip(SkipReason::OutputConflict));
    }
    let action = task.action();
    let backup = (same && action != OriginalFileAction::Delete && !matches!(task, Task::Index(_)))
        .then(|| backup_name(path, action));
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
            && let Some(r) = catalog.rescue(path, &img, hash)?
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
    let stage = match Staged::create(&dest, &encoded) {
        Err(AppError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(skip(SkipReason::OutputConflict));
        }
        v => v?,
    };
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
        fs::hard_link(path, p)?;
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
    if action != OriginalFileAction::Keep && (!same || backup.is_some()) {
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
    records: BTreeMap<PathBuf, Vec<MetadataJsonlRecord>>,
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
                    self.records
                        .entry(path.parent().unwrap().to_owned())
                        .or_default()
                        .push(r)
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
                    s.warnings.push((
                        path.to_owned(),
                        "出力先または一時ファイルが既に存在します".into(),
                    ))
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

    fn finish(mut self, action: OriginalFileAction) -> BatchSummary {
        let s = &mut self.summary;
        for (dir, rows) in self.records {
            if let Err(e) = metadata::upsert_metadata_jsonl(&dir, &rows) {
                s.errors.push((dir, e.to_string()))
            }
        }
        for group in self.originals.chunks(200) {
            let mut trash = Vec::new();
            let mut pairs = Vec::new();
            for item in group {
                if let Err(e) = item.check() {
                    s.errors.push((item.source.clone(), e.to_string()));
                    continue;
                }
                match action {
                    OriginalFileAction::Trash => {
                        trash.push(item.source.clone());
                        pairs.extend(item.rescued.as_ref());
                    }
                    OriginalFileAction::Delete => {
                        if let Err(e) = fs::remove_file(&item.source) {
                            s.errors.push((item.source.clone(), e.to_string()));
                        }
                    }
                    OriginalFileAction::Keep => {}
                }
            }
            if let Err(e) = recycle_bin::move_to_recycle_bin(&trash) {
                s.errors.push((trash[0].clone(), e.to_string()));
                continue;
            }
            for pair in pairs {
                if let Err(e) = pair.remove_pair() {
                    s.warnings.push((pair.path().to_owned(), e.to_string()))
                }
            }
        }
        self.summary
    }
}

fn build_lookup(files: &[PathBuf], s: &mut BatchSummary) -> Lookup {
    let mut lookup = Lookup::default();
    let mut dirs = std::collections::HashSet::new();
    for p in files {
        if extension(p) == "png" {
            continue;
        }
        let vol = drive(p);
        lookup.drives.entry(vol.clone()).or_insert_with(|| {
            Catalog::scan(p).unwrap_or_else(|e| {
                s.warnings.push((vol, e.to_string()));
                Catalog::default()
            })
        });
        let dir = p.parent().unwrap();
        if dirs.insert(dir) {
            match metadata::load_records(dir) {
                Ok(rows) => {
                    for r in rows.into_values() {
                        if let Some(h) = r.orig_sha256 {
                            lookup.hashes.insert(dir.join(r.stem), h);
                        }
                    }
                }
                Err(e) => s.warnings.push((dir.to_owned(), e.to_string())),
            }
        }
    }
    lookup
}

fn run(
    inputs: &[PathBuf],
    task: Task,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    let files = collect_input_files(inputs)?;
    let mut batch = Batch::default();
    batch.summary.total = files.len();
    let cancelled = || {
        cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    };
    if files.is_empty() || cancelled() {
        return Ok(batch.summary);
    }
    let lookup = if matches!(task,Task::Restore(o) if o.recycle_lookup && !o.dry_run) {
        build_lookup(&files, &mut batch.summary)
    } else {
        Lookup::default()
    };
    // Equal stems can target the same output and JSONL row.
    let mut groups = BTreeMap::<String, Vec<PathBuf>>::new();
    for p in files {
        groups
            .entry(p.with_extension("").to_string_lossy().to_lowercase())
            .or_default()
            .push(p)
    }
    let batch = Mutex::new(batch);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
        .min(groups.len());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(io::Error::other)?;
    pool.install(|| {
        groups
            .into_values()
            .collect::<Vec<_>>()
            .into_par_iter()
            .for_each(|group| {
                for path in group {
                    if cancelled() {
                        break;
                    }
                    let result = process(&path, task, &lookup);
                    batch.lock().unwrap().accept(&path, result, &progress);
                }
            })
    });
    Ok(batch.into_inner().unwrap().finish(task.action()))
}

pub fn run_compress(
    inputs: &[PathBuf],
    options: &CompressOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(inputs, Task::Compress(options), progress, cancel)
}

pub fn run_restore(
    inputs: &[PathBuf],
    options: &RestoreOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(inputs, Task::Restore(options), progress, cancel)
}

pub fn run_index(
    inputs: &[PathBuf],
    options: &IndexOptions,
    progress: Option<ProgressCallback>,
    cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    run(inputs, Task::Index(options), progress, cancel)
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
        drop(stage);
        assert!(!dir.path().join("x.png.tmp").exists());
        assert_eq!(fs::read(dest).unwrap(), bytes);
    }
}
