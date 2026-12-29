use super::*;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::io::{Cursor, Read, Write};

pub(super) const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const XMP: &str = "XML:com.adobe.xmp";
const MAX_METADATA: usize = 64 * 1024 * 1024;

fn error(e: impl ToString) -> AppError {
    AppError::Png(e.to_string())
}
fn invalid() -> AppError {
    error("Malformed PNG chunk")
}

fn split(b: &[u8]) -> AppResult<(&[u8], &[u8])> {
    let n = b.iter().position(|&c| c == 0).ok_or_else(invalid)?;
    Ok((&b[..n], &b[n + 1..]))
}
fn utf8(b: &[u8]) -> AppResult<String> {
    String::from_utf8(b.to_vec()).map_err(error)
}
fn latin(b: &[u8]) -> String {
    b.iter().copied().map(char::from).collect()
}
fn latin_bytes(s: &str) -> AppResult<Vec<u8>> {
    s.chars().map(|c| u8::try_from(c).map_err(error)).collect()
}

fn inflate(bytes: &[u8], budget: &mut usize) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut decoder = ZlibDecoder::new(bytes);
    decoder
        .by_ref()
        .take(*budget as u64 + 1)
        .read_to_end(&mut out)
        .map_err(error)?;
    *budget = budget
        .checked_sub(out.len())
        .ok_or_else(|| error("Metadata size limit"))?;
    Ok(out)
}

fn deflate(bytes: &[u8]) -> AppResult<Vec<u8>> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(bytes)?;
    Ok(z.finish()?)
}

fn read_text(m: &mut ImageMetadata, id: &[u8], data: &[u8], budget: &mut usize) -> AppResult<()> {
    let (key, body) = split(data)?;
    if !(1..=79).contains(&key.len()) {
        return Err(invalid());
    }
    let mut t = PngTextChunk {
        keyword: latin(key),
        kind: PngTextKind::Text,
        text: String::new(),
        compression_flag: 0,
        compression_method: 0,
        language_tag: String::new(),
        translated_keyword: String::new(),
    };
    match id {
        b"zTXt" => {
            t.kind = PngTextKind::Ztxt;
            t.compression_flag = 1;
            t.text = latin(&inflate(
                body.strip_prefix(&[0]).ok_or_else(invalid)?,
                budget,
            )?);
        }
        b"iTXt" => {
            let [flag @ 0..=1, 0, rest @ ..] = body else {
                return Err(invalid());
            };
            let (lang, rest) = split(rest)?;
            let (translated, rest) = split(rest)?;
            let value = if *flag == 1 {
                inflate(rest, budget)?
            } else {
                rest.to_vec()
            };
            let s = String::from_utf8(value).map_err(error)?;
            if t.keyword == XMP {
                m.xmp = Some(s.into_bytes());
                return Ok(());
            }
            t.kind = PngTextKind::Itxt;
            t.compression_flag = *flag;
            t.language_tag = utf8(lang)?;
            t.translated_keyword = utf8(translated)?;
            t.text = s;
        }
        _ => t.text = latin(body),
    }
    m.png_text_chunks.push(t);
    Ok(())
}

pub(super) fn inspect(data: &[u8]) -> AppResult<Header> {
    let mut b = &data[8..];
    let mut h = Header {
        kind: ImageEncodingKind::Png,
        width: 0,
        height: 0,
        alpha: false,
        metadata: ImageMetadata::default(),
    };
    let mut budget = MAX_METADATA;
    let mut idat = false;
    loop {
        let head = b.get(..8).ok_or_else(invalid)?;
        let n = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let id = &head[4..];
        let body = b.get(8..8 + n).ok_or_else(invalid)?;
        if b.get(8 + n..12 + n) != Some(&crc32fast::hash(&b[4..8 + n]).to_be_bytes()[..]) {
            return Err(error("Invalid CRC"));
        }
        b = &b[12 + n..];
        if h.width == 0 && id != b"IHDR" {
            return Err(invalid());
        }
        match id {
            b"IHDR" if n == 13 && h.width == 0 => {
                h.width = u32::from_be_bytes(body[..4].try_into().unwrap());
                h.height = u32::from_be_bytes(body[4..8].try_into().unwrap());
                if body[8] > 8 {
                    return Err(AppError::Unsupported(format!("{}-bit PNG", body[8])));
                }
                h.alpha = matches!(body[9], 4 | 6);
                rgba_len(h.width, h.height)?;
            }
            b"IEND" if idat && n == 0 && b.is_empty() => return Ok(h),
            b"IHDR" | b"IEND" => return Err(invalid()),
            b"IDAT" => idat = true,
            b"acTL" => return Err(AppError::Unsupported("Animated PNG".into())),
            b"tRNS" => h.alpha = true,
            b"eXIf" => {
                h.metadata.exif = Some(body.strip_prefix(b"Exif\0\0").unwrap_or(body).to_vec())
            }
            b"iCCP" => {
                let (_, profile) = split(body)?;
                h.metadata.icc_profile = Some(inflate(
                    profile.strip_prefix(&[0]).ok_or_else(invalid)?,
                    &mut budget,
                )?);
            }
            b"iTXt" | b"zTXt" | b"tEXt" => read_text(&mut h.metadata, id, body, &mut budget)?,
            _ => {}
        }
    }
}

pub(super) fn pixels(data: &[u8], h: &Header) -> AppResult<Vec<u8>> {
    let mut dec = png::Decoder::new(Cursor::new(data));
    dec.set_transformations(png::Transformations::EXPAND);
    dec.set_ignore_text_chunk(true);
    dec.set_ignore_iccp_chunk(true);
    let mut reader = dec.read_info().map_err(error)?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(invalid)?];
    let info = reader.next_frame(&mut buf).map_err(error)?;
    if info.color_type == png::ColorType::Rgba {
        return Ok(buf);
    }
    let mut rgba = Vec::with_capacity(rgba_len(h.width, h.height)?);
    for p in buf.chunks_exact(info.color_type.samples()) {
        match p {
            [g] => rgba.extend([*g, *g, *g, 255]),
            [g, a] => rgba.extend([*g, *g, *g, *a]),
            [r, g, b] => rgba.extend([*r, *g, *b, 255]),
            _ => return Err(invalid()),
        }
    }
    Ok(rgba)
}

fn chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) -> AppResult<()> {
    out.extend(u32::try_from(body.len()).map_err(error)?.to_be_bytes());
    let start = out.len();
    out.extend(id);
    out.extend(body);
    out.extend(crc32fast::hash(&out[start..]).to_be_bytes());
    Ok(())
}

fn write_text(out: &mut Vec<u8>, t: &PngTextChunk) -> AppResult<()> {
    let mut b = latin_bytes(&t.keyword)?;
    if !(1..=79).contains(&b.len())
        || b.contains(&0)
        || t.compression_method != 0
        || t.compression_flag > 1
    {
        return Err(invalid());
    }
    b.push(0);
    let id = match t.kind {
        PngTextKind::Text => {
            b.extend(latin_bytes(&t.text)?);
            b"tEXt"
        }
        PngTextKind::Ztxt => {
            b.push(0);
            b.extend(deflate(&latin_bytes(&t.text)?)?);
            b"zTXt"
        }
        PngTextKind::Itxt => {
            b.extend([t.compression_flag, 0]);
            b.extend(t.language_tag.as_bytes());
            b.push(0);
            b.extend(t.translated_keyword.as_bytes());
            b.push(0);
            if t.compression_flag == 1 {
                b.extend(deflate(t.text.as_bytes())?)
            } else {
                b.extend(t.text.as_bytes())
            }
            b"iTXt"
        }
    };
    chunk(out, id, &b)
}

pub fn encode(img: &DecodedImage, m: &ImageMetadata, keep_metadata: bool) -> AppResult<Vec<u8>> {
    let alpha = validate(img)?;
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width, img.height);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_color(if alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        let mut writer = enc.write_header().map_err(error)?;
        let packed;
        let buf = if alpha {
            &img.rgba
        } else {
            packed = rgb(img);
            &packed
        };
        writer.write_image_data(buf).map_err(error)?;
        writer.finish().map_err(error)?;
    }
    if keep_metadata {
        let mut chunks = Vec::new();
        if let Some(icc) = &m.icc_profile {
            let mut b = b"ICC\0\0".to_vec();
            b.extend(deflate(icc)?);
            chunk(&mut chunks, b"iCCP", &b)?;
        }
        if let Some(exif) = &m.exif {
            chunk(&mut chunks, b"eXIf", exif)?;
        }
        if let Some(xmp) = &m.xmp {
            let mut b = XMP.as_bytes().to_vec();
            b.extend([0; 5]);
            b.extend(xmp);
            chunk(&mut chunks, b"iTXt", &b)?;
        }
        for t in &m.png_text_chunks {
            write_text(&mut chunks, t)?
        }
        // The fixed-size IHDR ends at byte 33.
        out.splice(33..33, chunks);
    }
    Ok(out)
}
