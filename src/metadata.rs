use crate::types::*;
use chrono::{DateTime, Local, NaiveDateTime, SecondsFormat};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn unescape(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((prefix, rest)) = s.split_once('&') {
        out.push_str(prefix);
        let Some((name, tail)) = rest.split_once(';') else {
            out.push('&');
            s = rest;
            break;
        };
        let ch = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name
                .strip_prefix("#x")
                .and_then(|v| u32::from_str_radix(v, 16).ok())
                .or_else(|| name.strip_prefix('#')?.parse().ok())
                .and_then(char::from_u32),
        };
        if let Some(c) = ch {
            out.push(c);
            s = tail
        } else {
            out.push('&');
            s = rest
        }
    }
    out.push_str(s);
    out
}

#[derive(Default)]
struct Xmp {
    vrc: VrcMetadataRecord,
    created: Option<String>,
    photoshop: Option<String>,
    legacy_world: Option<String>,
    creator: Option<String>,
}

impl Xmp {
    fn field(&mut self, name: &str, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let slot = match name {
            "vrc:WorldID" => &mut self.vrc.world_id,
            "vrc:World" => &mut self.legacy_world,
            "vrc:WorldDisplayName" => &mut self.vrc.world_name,
            "vrc:AuthorID" => &mut self.vrc.author_id,
            "xmp:Author" => &mut self.vrc.author_name,
            "dc:creator" => &mut self.creator,
            "xmp:CreatorTool" => &mut self.vrc.creator_tool,
            "xmp:CreateDate" => &mut self.created,
            "photoshop:DateCreated" => &mut self.photoshop,
            _ => return,
        };
        slot.get_or_insert_with(|| value.to_string());
    }

    fn attributes(&mut self, mut rest: &str) {
        while let Some((name, after)) = rest.split_once('=') {
            let v = after.trim_start();
            let Some(quote @ ('\'' | '"')) = v.chars().next() else {
                break;
            };
            let Some((value, tail)) = v[1..].split_once(quote) else {
                break;
            };
            self.field(name.trim(), &unescape(value));
            rest = tail;
        }
    }

    fn parse(mut xml: &str) -> Self {
        let mut packet = Self::default();
        let mut stack: Vec<(&str, String)> = vec![];
        while let Some((text, rest)) = xml.split_once('<') {
            if let Some((_, buf)) = stack.last_mut() {
                buf.push_str(&unescape(text))
            }
            if let Some(comment) = rest.strip_prefix("!--") {
                let Some((_, tail)) = comment.split_once("-->") else {
                    break;
                };
                xml = tail;
                continue;
            }
            if let Some(cdata) = rest.strip_prefix("![CDATA[") {
                let Some((value, tail)) = cdata.split_once("]]>") else {
                    break;
                };
                if let Some((_, buf)) = stack.last_mut() {
                    buf.push_str(value)
                }
                xml = tail;
                continue;
            }
            let mut quote = None;
            let Some(end) = rest.find(|c| {
                match quote {
                    Some(q) if c == q => quote = None,
                    None if c == '"' || c == '\'' => quote = Some(c),
                    None if c == '>' => return true,
                    _ => {}
                }
                false
            }) else {
                break;
            };
            let tag = rest[..end].trim();
            xml = &rest[end + 1..];
            if tag.starts_with(['?', '!']) {
                continue;
            }
            if let Some(close) = tag.strip_prefix('/') {
                let Some((name, value)) = stack.pop() else {
                    break;
                };
                if name != close.trim() {
                    break;
                }
                if name == "rdf:li" && stack.iter().any(|(n, _)| *n == "dc:creator") {
                    packet.field("dc:creator", &value)
                } else {
                    packet.field(name, &value)
                }
            } else {
                let body = tag.trim_end_matches('/');
                let (name, attrs) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
                packet.attributes(attrs);
                if !tag.ends_with('/') {
                    if stack.len() >= 128 {
                        break;
                    }
                    stack.push((name, String::new()));
                }
            }
        }
        packet.vrc.world_id = packet.vrc.world_id.or(packet.legacy_world.take());
        packet.vrc.author_name = packet.vrc.author_name.or(packet.creator.take());
        packet
    }
}

struct Tiff<'a> {
    b: &'a [u8],
    little: bool,
}
impl Tiff<'_> {
    fn short(&self, i: usize) -> Option<u16> {
        let bytes = self.b.get(i..i + 2)?.try_into().ok()?;
        Some(if self.little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    }
    fn long(&self, i: usize) -> Option<u32> {
        let bytes = self.b.get(i..i + 4)?.try_into().ok()?;
        Some(if self.little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }
    fn rational(&self, i: usize) -> Option<f64> {
        let d = self.long(i + 4)?;
        if d == 0 {
            return None;
        }
        Some(f64::from(self.long(i)?) / f64::from(d))
    }
    fn parse(&self) -> Option<ExifMetadataRecord> {
        if self.short(2)? != 42 {
            return None;
        }
        let mut result = ExifMetadataRecord::default();
        let mut ifd = self.long(4)? as usize;
        for _ in 0..2 {
            let mut next = None;
            for k in 0..usize::from(self.short(ifd)?) {
                let pos = ifd + 2 + 12 * k;
                let Some(value) = self.long(pos + 8) else {
                    break;
                };
                let offset = value as usize;
                match (
                    self.short(pos)?,
                    self.short(pos + 2)?,
                    self.long(pos + 4)? as usize,
                ) {
                    (0x8769, 4, 1) => next = Some(offset),
                    (0x920a, 5, 1) => result.focal_length_mm = self.rational(offset),
                    (0x829d, 5, 1) => result.f_number = self.rational(offset),
                    (0x9003, 2, n) if n >= 19 => {
                        result.date_time_original = self
                            .b
                            .get(offset..offset + n)
                            .and_then(|b| std::str::from_utf8(b).ok())
                            .map(|s| s.trim_end_matches('\0').trim())
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                    _ => {}
                }
            }
            if let Some(i) = next { ifd = i } else { break }
        }
        Some(result)
    }
}

pub fn parse_exif(b: &[u8]) -> Option<ExifMetadataRecord> {
    let b = b.strip_prefix(b"Exif\0\0").unwrap_or(b);
    let little = match b.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    Tiff { b, little }.parse().filter(|m| !m.is_empty())
}

fn local(s: &str, fmt: &str) -> Option<String> {
    let dt = NaiveDateTime::parse_from_str(s, fmt)
        .ok()?
        .and_local_timezone(Local)
        .earliest()?;
    Some(dt.to_rfc3339_opts(SecondsFormat::AutoSi, false))
}

fn xmp_time(s: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.to_rfc3339_opts(SecondsFormat::AutoSi, false))
        .or_else(|| local(s, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|| local(s, "%Y-%m-%d %H:%M:%S%.f"))
}

fn filename_time(stem: &str) -> Option<String> {
    let mut parts = stem.strip_prefix("VRChat_")?.split('_');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    let (size, date, time) = if a.contains('x') {
        (a, b, c)
    } else {
        (c, a, b)
    };
    let (w, h) = size.split_once('x')?;
    if parts.next().is_some() || w.parse::<u32>().is_err() || h.parse::<u32>().is_err() {
        return None;
    }
    local(&format!("{date}_{time}"), "%Y-%m-%d_%H-%M-%S%.f")
}

pub(crate) fn record(
    path: &Path,
    kind: ImageEncodingKind,
    size: (u32, u32),
    m: &ImageMetadata,
    modified: SystemTime,
    orig_bytes: u64,
    bytes: u64,
) -> MetadataJsonlRecord {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let xmp = m
        .xmp
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(Xmp::parse)
        .unwrap_or_default();
    let exif = m.exif.as_deref().and_then(parse_exif);
    let captured_at = exif
        .as_ref()
        .and_then(|v| v.date_time_original.as_deref())
        .and_then(|s| local(s, "%Y:%m:%d %H:%M:%S"))
        .or_else(|| xmp.created.as_deref().and_then(xmp_time))
        .or_else(|| xmp.photoshop.as_deref().and_then(xmp_time))
        .or_else(|| filename_time(&stem))
        .unwrap_or_else(|| {
            DateTime::<Local>::from(modified).to_rfc3339_opts(SecondsFormat::Millis, false)
        });
    let text: BTreeMap<_, _> = m
        .png_text_chunks
        .iter()
        .map(|t| (t.keyword.clone(), t.text.clone()))
        .collect();
    MetadataJsonlRecord {
        stem,
        file: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        captured_at,
        width: size.0,
        height: size.1,
        format: kind.format_str().to_string(),
        mode: if kind.is_lossy() { "lossy" } else { "lossless" }.into(),
        orig_bytes,
        bytes,
        orig_sha256: m.orig_sha256.clone(),
        vrc: (!xmp.vrc.is_empty()).then_some(xmp.vrc),
        exif,
        png_text: (!text.is_empty()).then_some(text),
    }
}

fn normalize(r: &mut MetadataJsonlRecord) {
    if r.vrc.as_ref().is_some_and(VrcMetadataRecord::is_empty) {
        r.vrc = None
    }
    if r.exif.as_ref().is_some_and(ExifMetadataRecord::is_empty) {
        r.exif = None
    }
    if r.png_text.as_ref().is_some_and(BTreeMap::is_empty) {
        r.png_text = None
    }
}

pub fn merge_record(old: &MetadataJsonlRecord, r: MetadataJsonlRecord) -> MetadataJsonlRecord {
    merge(old, r, false)
}

fn merge(
    old: &MetadataJsonlRecord,
    mut r: MetadataJsonlRecord,
    rescued: bool,
) -> MetadataJsonlRecord {
    if !rescued && old.mode == "restored_from_lossy" && r.mode == "lossless" {
        r.mode.clone_from(&old.mode);
    }
    normalize(&mut r);
    r.orig_bytes = old.orig_bytes;
    r.orig_sha256 = old.orig_sha256.clone().or(r.orig_sha256);
    if r.exif.is_none() && r.vrc.is_none() {
        r.captured_at.clone_from(&old.captured_at)
    }
    r.vrc = r.vrc.or_else(|| old.vrc.clone());
    r.exif = r.exif.or_else(|| old.exif.clone());
    r.png_text = r.png_text.or_else(|| old.png_text.clone());
    normalize(&mut r);
    r
}

type Records = BTreeMap<String, MetadataJsonlRecord>;

fn read(dir: &Path) -> AppResult<(Records, Option<Vec<u8>>)> {
    let path = dir.join("metadata.jsonl");
    let bytes = match fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Records::new(), None)),
        v => v?,
    };
    let mut records = Records::new();
    let mut damaged = false;
    for (i, line) in bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(&bytes)
        .split(|&c| c == b'\n')
        .enumerate()
    {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<MetadataJsonlRecord>(line) {
            Ok(mut r) => {
                normalize(&mut r);
                records.insert(r.stem.clone(), r);
            }
            Err(e) => {
                damaged = true;
                eprintln!("{}:{}: {e}", path.display(), i + 1)
            }
        }
    }
    Ok((records, damaged.then_some(bytes)))
}

pub(crate) fn load_records(dir: &Path) -> AppResult<Records> {
    Ok(read(dir)?.0)
}

pub(crate) fn create_temp(dest: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dest.with_file_name(format!(".vrc-{}-{id}.tmp", std::process::id()));
        match File::options()
            .write(true)
            .create_new(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(&path)
        {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => return Ok((path, other?)),
        }
    }
}

pub fn upsert_metadata_jsonl(dir: &Path, records: &[MetadataJsonlRecord]) -> AppResult<()> {
    upsert_updates(dir, records.iter().map(|r| (r, false)))
}

pub(crate) fn upsert_updates<'a>(
    dir: &Path,
    records: impl Iterator<Item = (&'a MetadataJsonlRecord, bool)>,
) -> AppResult<()> {
    // Unique staging names alone would allow concurrent read-modify-write cycles.
    let _lock = File::options()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE)
        .open(dir.join("metadata.jsonl.lock"))?;
    let dest = dir.join("metadata.jsonl");
    let (temp, mut file) = create_temp(&dest)?;
    let result = (|| -> AppResult<()> {
        let (mut rows, damaged) = read(dir)?;
        if let Some(raw) = damaged {
            let backup = dir.join(format!(
                "metadata.jsonl.{}.bak",
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let mut b = File::create_new(&backup)?;
            b.write_all(&raw)?;
            b.sync_all()?;
            eprintln!("Original index saved to {}", backup.display());
        }
        for (r, rescued) in records {
            let mut row = r.clone();
            normalize(&mut row);
            if let Some(old) = rows.get(&row.stem) {
                row = merge(old, row, rescued)
            }
            rows.insert(row.stem.clone(), row);
        }
        let mut rows: Vec<_> = rows.into_values().collect();
        rows.sort_by_cached_key(|r| {
            (
                DateTime::parse_from_rfc3339(&r.captured_at).ok(),
                r.stem.clone(),
            )
        });
        let mut w = io::BufWriter::new(&mut file);
        for r in rows {
            serde_json::to_writer(&mut w, &r).map_err(|e| AppError::Metadata(e.to_string()))?;
            w.write_all(b"\n")?;
        }
        w.flush()?;
        drop(w);
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
