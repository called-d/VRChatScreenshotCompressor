use super::*;
use libwebp_sys::*;
use std::{mem::MaybeUninit, slice};

fn invalid() -> AppError {
    AppError::WebP("Malformed RIFF/WebP".into())
}

fn chunks(mut b: &[u8], mut visit: impl FnMut(&[u8; 4], &[u8]) -> AppResult<()>) -> AppResult<()> {
    if b.len() < 12
        || &b[..4] != b"RIFF"
        || &b[8..12] != b"WEBP"
        || u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize != b.len() - 8
    {
        return Err(invalid());
    }
    b = &b[12..];
    while !b.is_empty() {
        let head = b.get(..8).ok_or_else(invalid)?;
        let n = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
        let data = b.get(8..8 + n).ok_or_else(invalid)?;
        if n % 2 == 1 && b.get(8 + n) != Some(&0) {
            return Err(invalid());
        }
        visit(head[..4].try_into().unwrap(), data)?;
        b = &b[8 + n + n % 2..];
    }
    Ok(())
}

fn dimension(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], 0]) + 1
}

pub(super) fn inspect(b: &[u8]) -> AppResult<Header> {
    let mut canvas = None;
    let mut stream = None;
    let mut alpha = false;
    let mut metadata = ImageMetadata::default();
    chunks(b, |id, d| {
        match id {
            b"ANIM" | b"ANMF" => return Err(AppError::Unsupported("Animated WebP".into())),
            b"VP8X" => {
                if d.len() != 10 || canvas.is_some() || stream.is_some() {
                    return Err(invalid());
                }
                if d[0] & 2 != 0 {
                    return Err(AppError::Unsupported("Animated WebP".into()));
                }
                alpha |= d[0] & 0x10 != 0;
                canvas = Some((dimension(&d[4..]), dimension(&d[7..])));
            }
            b"VP8L" => {
                if d.len() < 5 || d[0] != 0x2f || stream.is_some() || d[4] & 0xe0 != 0 {
                    return Err(invalid());
                }
                let v = u32::from_le_bytes(d[1..5].try_into().unwrap());
                alpha |= v & (1 << 28) != 0;
                stream = Some((
                    ImageEncodingKind::WebPLossless,
                    (v & 0x3fff) + 1,
                    ((v >> 14) & 0x3fff) + 1,
                ));
            }
            b"VP8 " => {
                if d.len() < 10 || d[3..6] != [0x9d, 1, 0x2a] || stream.is_some() {
                    return Err(invalid());
                }
                let size = |i: usize| u32::from(u16::from_le_bytes([d[i], d[i + 1]]) & 0x3fff);
                stream = Some((ImageEncodingKind::WebPLossy, size(6), size(8)));
            }
            b"ALPH" => alpha = true,
            b"ICCP" => metadata.icc_profile = Some(d.to_vec()),
            b"EXIF" => metadata.exif = Some(d.strip_prefix(b"Exif\0\0").unwrap_or(d).to_vec()),
            b"XMP " => metadata.xmp = Some(d.to_vec()),
            b"vrcT" => read_custom(&mut metadata, d)?,
            _ => {}
        }
        Ok(())
    })?;
    let (kind, width, height) = stream.ok_or_else(invalid)?;
    if canvas.is_some_and(|c| c != (width, height)) {
        return Err(invalid());
    }
    Ok(Header {
        kind,
        width,
        height,
        alpha,
        metadata,
    })
}

pub(super) fn pixels(b: &[u8], h: &Header) -> AppResult<Vec<u8>> {
    let (mut w, mut height) = (0, 0);
    let len = rgba_len(h.width, h.height)?;
    // WebPDecodeRGBA allocates a contiguous width * height * 4 buffer owned by libwebp.
    unsafe {
        let ptr = WebPDecodeRGBA(b.as_ptr(), b.len(), &mut w, &mut height);
        if ptr.is_null() {
            return Err(invalid());
        }
        let result = if (w as u32, height as u32) == (h.width, h.height) {
            Ok(slice::from_raw_parts(ptr, len).to_vec())
        } else {
            Err(invalid())
        };
        WebPFree(ptr.cast());
        result
    }
}

fn bitstream(img: &DecodedImage, lossless: bool, quality: f32) -> AppResult<Vec<u8>> {
    if img.width > 16383 || img.height > 16383 {
        return Err(AppError::Unsupported("WebP dimensions exceed 16383".into()));
    }
    if !lossless && !(1.0..=100.0).contains(&quality) {
        return Err(AppError::WebP("Invalid quality".into()));
    }
    let init = || AppError::WebP("libwebp initialization failed".into());
    let mut config = WebPConfig::new().map_err(|_| init())?;
    let mut pic = WebPPicture::new().map_err(|_| init())?;
    if lossless {
        if unsafe { WebPConfigLosslessPreset(&mut config, 6) } == 0 {
            return Err(init());
        }
        config.lossless = 1;
        config.exact = 1;
    } else {
        config.lossless = 0;
        config.quality = quality;
    }
    pic.use_argb = 1;
    pic.width = img.width as i32;
    pic.height = img.height as i32;
    // validate() checked the stride and buffer length. The callback runs synchronously.
    unsafe {
        let mut writer = MaybeUninit::<WebPMemoryWriter>::zeroed();
        WebPMemoryWriterInit(writer.as_mut_ptr());
        let mut writer = writer.assume_init();
        pic.writer = Some(WebPMemoryWrite);
        pic.custom_ptr = (&raw mut writer).cast();
        let ok = WebPPictureImportRGBA(&mut pic, img.rgba.as_ptr(), img.width as i32 * 4) != 0
            && WebPEncode(&config, &mut pic) != 0;
        let result = if ok && !writer.mem.is_null() {
            Ok(slice::from_raw_parts(writer.mem, writer.size).to_vec())
        } else {
            Err(AppError::WebP(format!(
                "Encoding failed: {:?}",
                pic.error_code
            )))
        };
        WebPPictureFree(&mut pic);
        WebPMemoryWriterClear(&mut writer);
        result
    }
}

fn chunk(out: &mut Vec<u8>, key: &[u8; 4], d: &[u8]) -> AppResult<()> {
    out.extend(key);
    out.extend(u32::try_from(d.len()).map_err(|_| invalid())?.to_le_bytes());
    out.extend(d);
    if !d.len().is_multiple_of(2) {
        out.push(0)
    }
    Ok(())
}

pub fn encode(
    img: &DecodedImage,
    m: &ImageMetadata,
    lossless: bool,
    quality: f32,
) -> AppResult<Vec<u8>> {
    let alpha = validate(img)?;
    let raw = bitstream(img, lossless, quality)?;
    if !alpha && *m == ImageMetadata::default() {
        return Ok(raw);
    }
    let mut out = b"RIFF\0\0\0\0WEBP".to_vec();
    let mut x = [0; 10];
    x[0] = u8::from(m.icc_profile.is_some()) << 5
        | u8::from(alpha) << 4
        | u8::from(m.exif.is_some()) << 3
        | u8::from(m.xmp.is_some()) << 2;
    x[4..7].copy_from_slice(&(img.width - 1).to_le_bytes()[..3]);
    x[7..].copy_from_slice(&(img.height - 1).to_le_bytes()[..3]);
    chunk(&mut out, b"VP8X", &x)?;
    if let Some(d) = &m.icc_profile {
        chunk(&mut out, b"ICCP", d)?
    }
    chunks(&raw, |id, d| {
        if matches!(id, b"ALPH" | b"VP8L" | b"VP8 ") {
            chunk(&mut out, id, d)?
        }
        Ok(())
    })?;
    if let Some(d) = &m.exif {
        chunk(&mut out, b"EXIF", d)?
    }
    if let Some(d) = &m.xmp {
        chunk(&mut out, b"XMP ", d)?
    }
    if let Some(d) = custom(m)? {
        chunk(&mut out, b"vrcT", &d)?
    }
    let size = u32::try_from(out.len() - 8).map_err(|_| invalid())?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(out)
}
