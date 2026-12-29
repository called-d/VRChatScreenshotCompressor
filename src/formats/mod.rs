pub mod jxl_codec;
pub mod png_codec;
pub mod webp_codec;

use crate::types::*;
use std::{fs, path::Path};

pub(crate) struct Header {
    pub(crate) kind: ImageEncodingKind,
    pub(crate) width: u32,
    pub(crate) height: u32,
    alpha: bool,
    pub(crate) metadata: ImageMetadata,
}

pub(crate) fn rgba_len(w: u32, h: u32) -> AppResult<usize> {
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > 128 * 1024 * 1024 {
        return Err(AppError::Unsupported(format!("Image dimensions {w}x{h}")));
    }
    Ok(pixels as usize * 4)
}

fn validate(img: &DecodedImage) -> AppResult<bool> {
    if rgba_len(img.width, img.height)? != img.rgba.len() {
        return Err(AppError::Verification("Invalid RGBA buffer length".into()));
    }
    Ok(img.has_alpha || img.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255))
}

fn rgb(img: &DecodedImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.rgba.len() / 4 * 3);
    for p in img.rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&p[..3]);
    }
    out
}

fn custom(m: &ImageMetadata) -> AppResult<Option<Vec<u8>>> {
    let payload = VrcCustomPayload {
        version: VrcCustomPayload::CURRENT_VERSION,
        orig_sha256: m.orig_sha256.clone(),
        png_text_chunks: m.png_text_chunks.clone(),
    };
    if payload.is_empty() {
        return Ok(None);
    }
    serde_json::to_vec(&payload)
        .map(Some)
        .map_err(|e| AppError::Metadata(e.to_string()))
}

fn read_custom(m: &mut ImageMetadata, b: &[u8]) -> AppResult<()> {
    let p: VrcCustomPayload =
        serde_json::from_slice(b).map_err(|e| AppError::Metadata(e.to_string()))?;
    if p.version != VrcCustomPayload::CURRENT_VERSION {
        return Err(AppError::Unsupported(format!("vrcT version {}", p.version)));
    }
    m.orig_sha256 = p.orig_sha256;
    m.png_text_chunks = p.png_text_chunks;
    Ok(())
}

pub(crate) fn header(path: &Path, data: &[u8]) -> AppResult<Header> {
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let h = if data.starts_with(png_codec::SIGNATURE) {
        png_codec::inspect(data)?
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        webp_codec::inspect(data)?
    } else if data.starts_with(jxl_codec::SIGNATURE) || data.starts_with(b"\xff\x0a") {
        jxl_codec::inspect(data)?
    } else {
        return Err(AppError::Unsupported(path.display().to_string()));
    };
    if !ext.eq_ignore_ascii_case(h.kind.format_str()) {
        return Err(AppError::Unsupported(format!(
            "Extension mismatch: {}",
            path.display()
        )));
    }
    rgba_len(h.width, h.height)?;
    Ok(h)
}

pub fn probe_image(path: &Path) -> AppResult<ImageEncodingKind> {
    Ok(read_metadata_only(path)?.1)
}

pub type MetadataInfo = (ImageMetadata, ImageEncodingKind, Option<(u32, u32)>);

pub fn read_metadata_only(path: &Path) -> AppResult<MetadataInfo> {
    let h = header(path, &fs::read(path)?)?;
    Ok((h.metadata, h.kind, Some((h.width, h.height))))
}

pub fn decode_image(path: &Path) -> AppResult<(DecodedImage, ImageMetadata, ImageEncodingKind)> {
    decode_bytes(path, &fs::read(path)?)
}

pub(crate) fn decode_bytes(
    path: &Path,
    data: &[u8],
) -> AppResult<(DecodedImage, ImageMetadata, ImageEncodingKind)> {
    let h = header(path, data)?;
    Ok((decode_pixels(&h, data)?, h.metadata, h.kind))
}

pub(crate) fn decode_pixels(h: &Header, data: &[u8]) -> AppResult<DecodedImage> {
    let rgba = match h.kind {
        ImageEncodingKind::Png => png_codec::pixels(data, h)?,
        ImageEncodingKind::WebPLossy | ImageEncodingKind::WebPLossless => {
            webp_codec::pixels(data, h)?
        }
        ImageEncodingKind::JxlLossy | ImageEncodingKind::JxlLossless => jxl_codec::pixels(data)?,
    };
    if rgba.len() != rgba_len(h.width, h.height)? {
        return Err(AppError::Verification("Unexpected decoded size".into()));
    }
    let has_alpha = h.alpha || rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255);
    Ok(DecodedImage {
        width: h.width,
        height: h.height,
        rgba,
        has_alpha,
    })
}

pub fn encode_image(
    img: &DecodedImage,
    m: &ImageMetadata,
    options: &CompressOptions,
) -> AppResult<Vec<u8>> {
    let lossless = options.mode == CompressionMode::Lossless;
    match options.format {
        OutputFormat::WebP => webp_codec::encode(img, m, lossless, options.webp_quality),
        OutputFormat::Jxl => jxl_codec::encode(img, m, lossless, options.jxl_distance),
    }
}
