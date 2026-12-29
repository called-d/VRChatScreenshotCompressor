use crate::{formats, metadata::sha256, pipeline::check_cancel, types::*};
use std::{
    collections::HashMap,
    ffi::{OsString, c_void},
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, LocalFree, MAX_PATH},
    Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
    Storage::FileSystem::{GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW},
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::Shell::{
        FOF_NO_CONNECTED_ELEMENTS, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FileOperation, SHCreateItemFromParsingName,
        SHQUERYRBINFO, SHQueryRecycleBinW,
    },
};
use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl};

// The Authorization and Registry submodules are not enabled in windows-sys.
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        key: *mut c_void,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        ty: *mut u32,
        data: *mut c_void,
        len: *mut u32,
    ) -> u32;
    fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, out: *mut *mut u16) -> i32;
}

fn sid() -> AppResult<OsString> {
    // The token and aligned backing storage must outlive the SID pointer.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut len = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut len);
        if len < size_of::<TOKEN_USER>() as u32 {
            return Err(io::Error::last_os_error().into());
        }
        let mut buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut ptr = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut ptr) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut n = 0;
        while *ptr.add(n) != 0 {
            n += 1
        }
        let result = OsString::from_wide(std::slice::from_raw_parts(ptr, n));
        LocalFree(ptr.cast());
        Ok(result)
    }
}

fn shell_path(p: &Path) -> AppResult<PathBuf> {
    let absolute = std::path::absolute(p)?;
    let raw = absolute.as_os_str().encode_wide().collect::<Vec<_>>();
    let prefix: Vec<_> = r"\\?\".encode_utf16().collect();
    let unc: Vec<_> = r"\\?\UNC\".encode_utf16().collect();
    let plain = if let Some(rest) = raw.strip_prefix(unc.as_slice()) {
        let mut name = OsString::from(r"\\");
        name.push(OsString::from_wide(rest));
        name
    } else {
        OsString::from_wide(raw.strip_prefix(prefix.as_slice()).unwrap_or(&raw))
    };
    Ok(PathBuf::from(plain))
}

fn checked(hr: HRESULT, operation: &str) -> AppResult<()> {
    if hr < 0 {
        return Err(AppError::RecycleBin(format!("{operation}: {hr:#010x}")));
    }
    Ok(())
}

fn user_setting(key: &str, name: &str) -> AppResult<Option<u32>> {
    const HKCU: *mut c_void = -2147483647isize as _;
    const RRF_RT_REG_DWORD: u32 = 16;
    let key: Vec<_> = key.encode_utf16().chain(Some(0)).collect();
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let mut data = 0u32;
    let mut len = size_of::<u32>() as u32;
    match unsafe {
        RegGetValueW(
            HKCU,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut data).cast(),
            &mut len,
        )
    } {
        0 => Ok(Some(data)),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        code => Err(io::Error::from_raw_os_error(code as i32).into()),
    }
}

fn volume_quota(root: &[u16]) -> AppResult<Option<u64>> {
    let mut guid = [0u16; 50];
    if unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let volume = String::from_utf16_lossy(&guid);
    let guid = volume
        .trim_end_matches('\0')
        .trim_end_matches('\\')
        .strip_prefix(r"\\?\Volume")
        .ok_or_else(|| AppError::RecycleBin("Unknown volume".into()))?;
    let key =
        format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
    if user_setting(&key, "NukeOnDelete")?.unwrap_or(0) != 0 {
        return Err(AppError::RecycleBin("NukeOnDelete is enabled".into()));
    }
    let mut info = SHQUERYRBINFO {
        cbSize: size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    checked(
        unsafe { SHQueryRecycleBinW(root.as_ptr(), &mut info) },
        "SHQueryRecycleBinW",
    )?;
    let used = u64::try_from(info.i64Size)
        .map_err(|_| AppError::RecycleBin("Invalid Recycle Bin usage".into()))?;
    Ok(user_setting(&key, "MaxCapacity")?
        .map(|mb| (u64::from(mb) * 1024 * 1024).saturating_sub(used)))
}

fn checked_path(
    path: &Path,
    quotas: &mut HashMap<Vec<u16>, Option<u64>>,
    queue: impl FnOnce(&[u16]) -> AppResult<()>,
) -> AppResult<()> {
    const DRIVE_FIXED: u32 = 3;
    let path = shell_path(path)?;
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.len() >= MAX_PATH as usize
        || wide.iter().any(|c| matches!(*c, 0 | 42 | 63))
        || !matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return Err(AppError::RecycleBin(
            "Unsafe Shell path or MAX_PATH exceeded".into(),
        ));
    }
    wide.push(0);
    let meta = fs::symlink_metadata(&path)?;
    let mut root = [0; MAX_PATH as usize + 1];
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if !meta.is_file() || unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(AppError::RecycleBin(
            "Expected a file on a fixed drive".into(),
        ));
    }
    let root = &root[..=root.iter().position(|&u| u == 0).unwrap()];
    let remaining = match quotas.entry(root.to_vec()) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => e.insert(volume_quota(root)?),
    };
    if let Some(bytes) = remaining {
        let left = bytes
            .checked_sub(meta.len())
            .filter(|&left| left > 0)
            .ok_or_else(|| AppError::RecycleBin("Recycle Bin capacity exceeded".into()))?;
        queue(&wide)?;
        *bytes = left;
        Ok(())
    } else {
        queue(&wide)
    }
}

// windows-sys provides the Shell entry points but no IFileOperation bindings.
// Unused slots follow the SDK's ShObjIdl_core.h vtable order.
type Interface = *mut c_void;
#[repr(C)]
struct FileOperationVtbl {
    base: IUnknown_Vtbl,
    advise_unadvise: [usize; 2],
    set_flags: unsafe extern "system" fn(Interface, u32) -> HRESULT,
    set_progress_message_through_copy_items: [usize; 12],
    delete_item: unsafe extern "system" fn(Interface, Interface, Interface) -> HRESULT,
    delete_items_new_item: [usize; 2],
    perform: unsafe extern "system" fn(Interface) -> HRESULT,
    aborted: unsafe extern "system" fn(Interface, *mut i32) -> HRESULT,
}

struct ComPtr(Interface);
impl Drop for ComPtr {
    fn drop(&mut self) {
        unsafe {
            ((**self.0.cast::<*const IUnknown_Vtbl>()).Release)(self.0);
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn queue_delete(op: &ComPtr, v: &FileOperationVtbl, wide: &[u16]) -> AppResult<()> {
    const IID_SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
    let mut item = null_mut();
    unsafe {
        checked(
            SHCreateItemFromParsingName(wide.as_ptr(), null_mut(), &IID_SHELL_ITEM, &mut item),
            "SHCreateItemFromParsingName",
        )?;
        let item = ComPtr(item);
        checked(
            (v.delete_item)(op.0, item.0, null_mut()),
            "IFileOperation::DeleteItem",
        )
    }
}

fn perform(paths: &[PathBuf], results: &mut [AppResult<()>]) -> AppResult<()> {
    const IID_FILE_OPERATION: GUID = GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
    checked(
        unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED as u32) },
        "CoInitializeEx",
    )?;
    let _apartment = Apartment;
    let mut raw = null_mut();
    checked(
        unsafe {
            CoCreateInstance(
                &FileOperation,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_FILE_OPERATION,
                &mut raw,
            )
        },
        "CoCreateInstance",
    )?;
    let op = ComPtr(raw);
    let v = unsafe { &**op.0.cast::<*const FileOperationVtbl>() };
    // ALLOWUNDO is best-effort and can silently fall back to a permanent delete.
    let flags = FOFX_RECYCLEONDELETE
        | FOF_WANTNUKEWARNING
        | FOF_NO_CONNECTED_ELEMENTS
        | FOF_SILENT
        | FOF_NOERRORUI
        | FOF_NOCONFIRMATION;
    checked(
        unsafe { (v.set_flags)(op.0, flags) },
        "IFileOperation::SetOperationFlags",
    )?;
    let mut quotas = HashMap::new();
    for (path, result) in paths.iter().zip(results.iter_mut()) {
        *result = checked_path(path, &mut quotas, |wide| queue_delete(&op, v, wide));
    }
    if results.iter().all(Result::is_err) {
        return Ok(());
    }
    let status = unsafe { (v.perform)(op.0) };
    let mut aborted = 0;
    let queried = unsafe { (v.aborted)(op.0, &mut aborted) };
    checked(status, "IFileOperation::PerformOperations")?;
    checked(queried, "IFileOperation::GetAnyOperationsAborted")?;
    if aborted != 0 {
        return Err(AppError::RecycleBin("IFileOperation aborted".into()));
    }
    Ok(())
}

fn reconcile(paths: &[PathBuf], results: &mut [AppResult<()>], status: AppResult<()>) {
    for (path, result) in paths.iter().zip(results) {
        if result.is_ok() {
            *result = match fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
                Ok(_) => Err(AppError::RecycleBin(match &status {
                    Err(e) => format!("{e}; file remains"),
                    Ok(()) => "File remains after IFileOperation".into(),
                })),
            };
        }
    }
}

pub(crate) fn recycle_each(paths: &[PathBuf]) -> Vec<AppResult<()>> {
    let mut results: Vec<_> = paths.iter().map(|_| Ok(())).collect();
    if !paths.is_empty() {
        let status = perform(paths, &mut results);
        reconcile(paths, &mut results, status);
    }
    results
}

pub fn move_to_recycle_bin(paths: &[PathBuf]) -> AppResult<()> {
    let errors: Vec<_> = paths
        .iter()
        .zip(recycle_each(paths))
        .filter_map(|(p, r)| r.err().map(|e| format!("{}: {e}", p.display())))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(AppError::RecycleBin(errors.join("\n")))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct RecycleBinEntry {
    pub original_path: PathBuf,
    pub original_size: u64,
    pub deleted_filetime: u64,
}

pub fn parse_recycle_i_file(bytes: &[u8]) -> Option<RecycleBinEntry> {
    let long = |i: usize| Some(u64::from_le_bytes(bytes.get(i..i + 8)?.try_into().ok()?));
    let path = match long(0)? {
        1 => bytes.get(24..544)?,
        2 => {
            let n = u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?) as usize;
            bytes.get(28..28 + 2 * n)?
        }
        _ => return None,
    };
    let units: Vec<_> = path
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&c| c != 0)
        .collect();
    if units.is_empty() {
        return None;
    }
    Some(RecycleBinEntry {
        original_path: OsString::from_wide(&units).into(),
        original_size: long(8)?,
        deleted_filetime: long(16)?,
    })
}

pub type Thumbnail = [[u8; 4]; 256];
pub fn compute_thumbnail_16x16(img: &DecodedImage) -> Thumbnail {
    let mut thumb = [[0; 4]; 256];
    let (w, h) = (img.width as usize, img.height as usize);
    if w == 0 || h == 0 || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(img.rgba.len()) {
        return thumb;
    }
    for (i, cell) in thumb.iter_mut().enumerate() {
        let (x, y) = (i % 16, i / 16);
        let (x0, y0) = (x * w / 16, y * h / 16);
        let (x1, y1) = (
            ((x + 1) * w / 16).max(x0 + 1),
            ((y + 1) * h / 16).max(y0 + 1),
        );
        let mut sum = [0u64; 4];
        for row in y0..y1 {
            for p in img.rgba[(row * w + x0) * 4..(row * w + x1) * 4]
                .as_chunks::<4>()
                .0
            {
                for k in 0..3 {
                    sum[k] += u64::from(p[k]) * u64::from(p[3]) / 255
                }
                sum[3] += u64::from(p[3]);
            }
        }
        *cell = sum.map(|v| (v / ((x1 - x0) * (y1 - y0)) as u64) as u8);
    }
    thumb
}

pub fn thumbnails_similar(a: &Thumbnail, b: &Thumbnail) -> bool {
    let mut error = 0u64;
    for (x, y) in a.iter().flatten().zip(b.iter().flatten()) {
        let diff = u64::from(x.abs_diff(*y));
        error += diff * diff;
    }
    error <= 8 * 8 * 256 * 4
}

/// Checks decoded pixels independently of the candidate's original-file hash.
pub fn matches_recycle_pixels(
    current: &DecodedImage,
    kind: ImageEncodingKind,
    candidate: &DecodedImage,
) -> bool {
    if (candidate.width, candidate.height) != (current.width, current.height) {
        return false;
    }
    // The original hash can survive edits to the current image.
    if kind.is_lossy() {
        thumbnails_similar(
            &compute_thumbnail_16x16(current),
            &compute_thumbnail_16x16(candidate),
        )
    } else {
        candidate.rgba == current.rgba
    }
}

#[derive(Clone)]
struct Candidate {
    entry: RecycleBinEntry,
    info: PathBuf,
    data: PathBuf,
    png: bool,
}

fn key(path: &Path) -> String {
    path.with_extension("").to_string_lossy().to_lowercase()
}

#[derive(Default)]
pub(crate) struct Catalog {
    entries: HashMap<String, Vec<Candidate>>,
}

impl Catalog {
    pub(crate) fn scan(target: &Path, cancel: Option<&CancelFlag>) -> AppResult<Self> {
        check_cancel(cancel)?;
        let absolute = shell_path(target)?;
        let drive = absolute
            .ancestors()
            .last()
            .ok_or_else(|| AppError::RecycleBin("No volume".into()))?;
        let dir = drive.join("$Recycle.Bin").join(sid()?);
        Self::scan_dir(&dir, cancel)
    }

    pub(crate) fn scan_dir(dir: &Path, cancel: Option<&CancelFlag>) -> AppResult<Self> {
        check_cancel(cancel)?;
        let mut catalog = Self::default();
        let files = match fs::read_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(catalog),
            v => v?,
        };
        for file in files {
            check_cancel(cancel)?;
            let Ok(file) = file else { continue };
            let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(suffix) = name.strip_prefix("$I") else {
                continue;
            };
            if !file
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= 65564)
            {
                continue;
            }
            let info = file.path();
            let Some(entry) = fs::read(&info).ok().and_then(|b| parse_recycle_i_file(&b)) else {
                continue;
            };
            let ext = entry
                .original_path
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "png" | "webp" | "jxl") {
                continue;
            }
            let data = info.with_file_name(format!("$R{suffix}"));
            if !fs::symlink_metadata(&data)
                .is_ok_and(|m| m.is_file() && m.len() == entry.original_size)
            {
                continue;
            }
            let candidate = Candidate {
                entry,
                info,
                data,
                png: ext == "png",
            };
            let k = key(&candidate.entry.original_path);
            if !candidate.png
                && let Some(base) = k.strip_suffix(".vrc-original")
            {
                catalog
                    .entries
                    .entry(base.to_owned())
                    .or_default()
                    .push(candidate.clone());
            }
            catalog.entries.entry(k).or_default().push(candidate);
        }
        for v in catalog.entries.values_mut() {
            check_cancel(cancel)?;
            v.sort_by_key(|c| (!c.png, std::cmp::Reverse(c.entry.deleted_filetime)));
        }
        Ok(catalog)
    }

    fn candidates(&self, target: &Path) -> AppResult<&[Candidate]> {
        Ok(self
            .entries
            .get(&key(&shell_path(target)?))
            .map_or(&[], Vec::as_slice))
    }

    pub(crate) fn rescue(
        &self,
        target: &Path,
        img: &DecodedImage,
        current_kind: ImageEncodingKind,
        hash: Option<&str>,
        cancel: Option<&CancelFlag>,
    ) -> AppResult<Option<Rescue>> {
        check_cancel(cancel)?;
        for c in self.candidates(target)? {
            check_cancel(cancel)?;
            let Ok(bytes) = fs::read(&c.data) else {
                continue;
            };
            let Ok(header) = formats::header(&c.entry.original_path, &bytes) else {
                continue;
            };
            if (header.width, header.height) != (img.width, img.height) || header.kind.is_lossy() {
                continue;
            }
            let digest = sha256(&bytes);
            let original_hash = if c.png {
                Some(digest.as_str())
            } else {
                header.metadata.orig_sha256.as_deref()
            };
            if let Some(h) = hash
                && !original_hash.is_some_and(|s| s.eq_ignore_ascii_case(h))
            {
                continue;
            }
            check_cancel(cancel)?;
            let Ok(decoded) = formats::decode_pixels(&header, &bytes) else {
                continue;
            };
            check_cancel(cancel)?;
            let matches = matches_recycle_pixels(img, current_kind, &decoded);
            check_cancel(cancel)?;
            if !matches {
                continue;
            }
            return Ok(Some(Rescue {
                image: decoded,
                metadata: header.metadata,
                candidate: MatchedPair {
                    entry: c.clone(),
                    hash: digest,
                },
                original_png: c.png.then_some(bytes),
            }));
        }
        check_cancel(cancel)?;
        Ok(None)
    }
}

pub(crate) struct Rescue {
    pub image: DecodedImage,
    pub metadata: ImageMetadata,
    pub original_png: Option<Vec<u8>>,
    pub candidate: MatchedPair,
}

pub(crate) struct MatchedPair {
    entry: Candidate,
    hash: String,
}

impl MatchedPair {
    pub(crate) fn path(&self) -> &Path {
        &self.entry.data
    }
    pub(crate) fn remove_pair(&self) -> AppResult<()> {
        let pair = &self.entry;
        let m = fs::symlink_metadata(&pair.data)?;
        if !m.is_file()
            || m.len() != pair.entry.original_size
            || sha256(&fs::read(&pair.data)?) != self.hash
            || parse_recycle_i_file(&fs::read(&pair.info)?).as_ref() != Some(&pair.entry)
        {
            return Err(AppError::RecycleBin("Recycle Bin entry changed".into()));
        }
        fs::remove_file(&pair.data)?;
        fs::remove_file(&pair.info)?;
        Ok(())
    }
}

pub fn find_recycle_candidates(target_path: &Path) -> AppResult<Vec<PathBuf>> {
    Ok(Catalog::scan(target_path, None)?
        .candidates(target_path)?
        .iter()
        .map(|c| c.data.clone())
        .collect())
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::tempdir;

    pub(crate) fn add(dir: &Path, name: &str, prior: &Path, bytes: &[u8], filetime: u64) {
        let path: Vec<_> = prior.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut info = 2u64.to_le_bytes().to_vec();
        info.extend((bytes.len() as u64).to_le_bytes());
        info.extend(filetime.to_le_bytes());
        info.extend((path.len() as u32).to_le_bytes());
        for u in path {
            info.extend(u.to_le_bytes())
        }
        fs::write(dir.join(format!("$I{name}")), info).unwrap();
        fs::write(dir.join(format!("$R{name}")), bytes).unwrap();
    }

    #[test]
    fn partial_failure_reports_only_rejected_or_remaining_files() {
        let dir = tempdir().unwrap();
        let paths = [
            dir.path().join("moved.png"),
            dir.path().join("locked.png"),
            dir.path()
                .join("a".repeat(150))
                .join("b".repeat(150))
                .join("long.png"),
            PathBuf::from(r"\\host\share\photo.png"),
        ];
        fs::write(&paths[1], b"untouched").unwrap();
        let mut results = vec![Ok(()), Ok(())];
        for path in &paths[2..] {
            results.push(checked_path(path, &mut HashMap::new(), |_| {
                panic!("unsafe path queued")
            }));
        }
        reconcile(
            &paths,
            &mut results,
            Err(AppError::RecycleBin("aborted".into())),
        );
        assert!(results[0].is_ok());
        assert!(
            results[1]
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("aborted")
        );
        assert!(results[2..].iter().all(Result::is_err));
        assert_eq!(fs::read(&paths[1]).unwrap(), b"untouched");
    }

    #[test]
    fn shell_paths_and_sid() {
        assert!(sid().unwrap().to_string_lossy().starts_with("S-1-"));
        assert_eq!(
            shell_path(Path::new(r"\\?\C:\Photos\img.png")).unwrap(),
            Path::new(r"C:\Photos\img.png")
        );
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\host\photos\img.png")).unwrap(),
            Path::new(r"\\host\photos\img.png")
        );
    }

    #[test]
    fn rescue_prefers_newest_matching_png_then_lossless_and_verifies_before_removal() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let target = dir.join("Photo.webp");
        let png = dir.join("PHOTO.PNG");
        let img = DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![21, 34, 56, 255],
            has_alpha: false,
        };
        let bytes = formats::png_codec::encode(&img, &Default::default(), true).unwrap();
        let hash = sha256(&bytes);
        let m = ImageMetadata {
            orig_sha256: Some(hash.clone()),
            ..Default::default()
        };
        let webp = formats::webp_codec::encode(&img, &m, true, 85.).unwrap();
        let lossy = formats::webp_codec::encode(&img, &m, false, 85.).unwrap();
        let mut other = img.clone();
        other.rgba.fill(255);
        let wrong = formats::png_codec::encode(&other, &m, true).unwrap();
        add(dir, "old.png", &png, &bytes, 1);
        add(dir, "new.png", &png, &bytes, 2);
        add(dir, "wrong.png", &png, &wrong, 3);
        add(
            dir,
            "other.png",
            &dir.join("elsewhere/photo.png"),
            &bytes,
            4,
        );
        add(dir, "original.webp", &target, &webp, 5);
        add(dir, "lossy.webp", &target, &lossy, 6);
        let catalog = Catalog::scan_dir(dir, None).unwrap();
        let rescue = |sha: Option<&str>| {
            catalog
                .rescue(&target, &img, ImageEncodingKind::WebPLossless, sha, None)
                .unwrap()
                .unwrap()
        };
        assert!(
            catalog
                .rescue(
                    &target,
                    &img,
                    ImageEncodingKind::WebPLossless,
                    Some("different"),
                    None
                )
                .unwrap()
                .is_none()
        );
        let first = rescue(Some(&hash));
        assert_eq!(first.original_png.as_ref(), Some(&bytes));
        assert_eq!(first.candidate.path(), dir.join("$Rnew.png"));
        first.candidate.remove_pair().unwrap();
        assert!(!dir.join("$Inew.png").exists());
        let next = rescue(None);
        assert_eq!(next.candidate.path(), dir.join("$Rold.png"));
        next.candidate.remove_pair().unwrap();
        let last = rescue(Some(&hash));
        assert!(last.original_png.is_none());
        assert_eq!(last.image, img);
        assert_eq!(last.candidate.path(), dir.join("$Roriginal.webp"));
        fs::write(last.candidate.path(), vec![0; webp.len()]).unwrap();
        assert!(last.candidate.remove_pair().is_err());
        assert!(dir.join("$Ioriginal.webp").exists());
    }
}
