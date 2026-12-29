use crate::{formats, metadata::sha256, types::*};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
    Storage::FileSystem::GetDriveTypeW,
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    },
};

// The Authorization submodule is not enabled in windows-sys.
#[link(name = "advapi32")]
unsafe extern "system" {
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

pub fn move_to_recycle_bin(paths: &[PathBuf]) -> AppResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut names = Vec::new();
    for p in paths {
        let path = shell_path(p)?;
        // FOF_ALLOWUNDO may silently become permanent deletion on network drives.
        const DRIVE_FIXED: u32 = 3;
        let root: Vec<_> = path
            .ancestors()
            .last()
            .unwrap()
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED
            || wide.iter().any(|c| matches!(*c, 0 | 42 | 63))
            || wide.len() >= 260
            || !fs::symlink_metadata(&path)?.is_file()
        {
            return Err(AppError::RecycleBin(format!(
                "Unsafe Shell path: {}",
                path.display()
            )));
        }
        names.extend(wide);
        names.push(0);
    }
    names.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: names.as_ptr(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.fAnyOperationsAborted != 0 {
        return Err(AppError::RecycleBin(format!(
            "SHFileOperationW: {code}, aborted={}",
            op.fAnyOperationsAborted
        )));
    }
    Ok(())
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
    pub(crate) fn scan(target: &Path) -> AppResult<Self> {
        let absolute = shell_path(target)?;
        let drive = absolute
            .ancestors()
            .last()
            .ok_or_else(|| AppError::RecycleBin("No volume".into()))?;
        let dir = drive.join("$Recycle.Bin").join(sid()?);
        Self::scan_dir(&dir)
    }

    fn scan_dir(dir: &Path) -> AppResult<Self> {
        let mut catalog = Self::default();
        let files = match fs::read_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(catalog),
            v => v?,
        };
        for file in files.flatten() {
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
        hash: Option<&str>,
    ) -> AppResult<Option<Rescue>> {
        let thumb = hash.is_none().then(|| compute_thumbnail_16x16(img));
        for c in self.candidates(target)? {
            let Ok(bytes) = fs::read(&c.data) else {
                continue;
            };
            if c.png && hash.is_some_and(|h| !h.eq_ignore_ascii_case(&sha256(&bytes))) {
                continue;
            }
            let Ok((decoded, m, kind)) = formats::decode_bytes(&c.entry.original_path, &bytes)
            else {
                continue;
            };
            if (decoded.width, decoded.height) != (img.width, img.height) || kind.is_lossy() {
                continue;
            }
            if let Some(h) = hash {
                if !c.png
                    && !m
                        .orig_sha256
                        .as_ref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(h))
                {
                    continue;
                }
            } else if !thumbnails_similar(
                thumb.as_ref().unwrap(),
                &compute_thumbnail_16x16(&decoded),
            ) {
                continue;
            }
            return Ok(Some(Rescue {
                image: decoded,
                metadata: m,
                candidate: MatchedPair {
                    entry: c.clone(),
                    hash: sha256(&bytes),
                },
                original_png: c.png.then_some(bytes),
            }));
        }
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
    Ok(Catalog::scan(target_path)?
        .candidates(target_path)?
        .iter()
        .map(|c| c.data.clone())
        .collect())
}
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn add(dir: &Path, name: &str, prior: &Path, bytes: &[u8], filetime: u64) {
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
        let catalog = Catalog::scan_dir(dir).unwrap();
        let rescue = |sha: Option<&str>| catalog.rescue(&target, &img, sha).unwrap().unwrap();
        assert!(
            catalog
                .rescue(&target, &img, Some("different"))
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
