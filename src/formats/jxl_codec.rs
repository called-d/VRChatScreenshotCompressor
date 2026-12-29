use super::*;
use jpegxl_rs::{
    decode::{ColorProfileTarget, Event, Events, PixelFormat},
    decoder_builder,
    encode::{ColorEncoding, EncoderFrame},
    encoder_builder,
};
use std::borrow::Cow;

pub(super) const SIGNATURE: &[u8] = b"\0\0\0\x0cJXL \r\n\x87\n";
const VRC: &[u8; 16] = b"VRCSCOMP-VRCT-01";
const ICC: &[u8; 16] = b"VRCSCOMP-ICCP-01";

fn error(e: impl ToString) -> AppError {
    AppError::Jxl(e.to_string())
}
fn invalid() -> AppError {
    error("Malformed JPEG XL stream")
}
fn u32be(d: &[u8]) -> AppResult<u32> {
    Ok(u32::from_be_bytes(
        d.get(..4).ok_or_else(invalid)?.try_into().unwrap(),
    ))
}

fn metadata_box(m: &mut ImageMetadata, id: &[u8], d: &[u8]) -> AppResult<()> {
    match id {
        b"xml " => m.xmp = Some(d.to_vec()),
        b"Exif" => {
            let offset = 4 + u32be(d)? as usize;
            m.exif = Some(d.get(offset..).ok_or_else(invalid)?.to_vec())
        }
        b"uuid" if d.starts_with(VRC) => read_custom(m, &d[16..])?,
        b"uuid" if d.starts_with(ICC) => m.icc_profile = Some(d[16..].to_vec()),
        _ => {}
    }
    Ok(())
}

fn decompress_boxes(mut bytes: &[u8], m: &mut ImageMetadata) -> AppResult<()> {
    let mut decoder = decoder_builder().decompress(true).build().map_err(error)?;
    let mut session = decoder.session(Events::BOX).map_err(error)?;
    session.close_input();
    let mut current = None;
    loop {
        match session.process(&mut bytes).map_err(error)? {
            Event::Box(h) if matches!(&h.box_type, b"Exif" | b"xml " | b"uuid") => {
                current = Some(h.box_type);
                session.set_box_buffer(4096).map_err(error)?;
            }
            Event::BoxComplete(data) => {
                metadata_box(m, &current.take().ok_or_else(invalid)?, &data)?
            }
            Event::Success if current.is_none() => return Ok(()),
            Event::Success | Event::NeedMoreInput => return Err(invalid()),
            _ => {}
        }
    }
}

fn unpack<'a>(bytes: &'a [u8], m: &mut ImageMetadata) -> AppResult<Cow<'a, [u8]>> {
    if bytes.starts_with(b"\xff\x0a") {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut b = bytes.strip_prefix(SIGNATURE).ok_or_else(invalid)?;
    let mut stream = None;
    let mut parts = Vec::new();
    let mut next = 0;
    let mut complete = false;
    let mut ftyp = false;
    let mut compressed = false;
    while !b.is_empty() {
        let id = b.get(4..8).ok_or_else(invalid)?;
        let (start, size) = match u32be(b)? {
            0 => (8, b.len()),
            1 => (
                16,
                u64::from_be_bytes(b.get(8..16).ok_or_else(invalid)?.try_into().unwrap()) as usize,
            ),
            n => (8, n as usize),
        };
        let d = b.get(start..size).ok_or_else(invalid)?;
        b = &b[size..];
        if !ftyp && id != b"ftyp" {
            return Err(invalid());
        }
        match id {
            b"ftyp" => {
                if ftyp
                    || d.len() < 12
                    || !d.len().is_multiple_of(4)
                    || !d[8..].as_chunks::<4>().0.contains(b"jxl ")
                {
                    return Err(invalid());
                }
                ftyp = true;
            }
            b"jxlc" => {
                if complete || next != 0 {
                    return Err(invalid());
                }
                stream = Some(d);
                complete = true;
            }
            b"jxlp" => {
                let index = u32be(d)?;
                if complete || index & 0x7fff_ffff != next {
                    return Err(invalid());
                }
                next += 1;
                complete = index >> 31 != 0;
                parts.extend_from_slice(&d[4..]);
            }
            b"brob" if matches!(d.get(..4), Some(b"Exif" | b"xml " | b"uuid")) => {
                compressed = true;
            }
            _ => metadata_box(m, id, d)?,
        }
    }
    if !complete {
        return Err(invalid());
    }
    if compressed {
        decompress_boxes(bytes, m)?;
    }
    Ok(match stream {
        Some(d) => Cow::Borrowed(d),
        None => Cow::Owned(parts),
    })
}

pub(super) fn inspect(bytes: &[u8]) -> AppResult<Header> {
    let mut metadata = ImageMetadata::default();
    let stream = unpack(bytes, &mut metadata)?;
    let mut input = stream.as_ref();
    let mut decoder = decoder_builder().build().map_err(error)?;
    let mut session = decoder
        .session(
            Events::BASIC_INFO | Events::COLOR_ENCODING | Events::PREVIEW_IMAGE | Events::FRAME,
        )
        .map_err(error)?;
    let mut first = None;
    loop {
        match session.process(&mut input).map_err(error)? {
            Event::BasicInfo(info) => {
                if info.have_animation == true.into()
                    || info.bits_per_sample > 8
                    || info.alpha_bits > 8
                {
                    return Err(AppError::Unsupported(
                        "Animated or high bit depth JXL".into(),
                    ));
                }
                rgba_len(info.xsize, info.ysize)?;
            }
            Event::ColorEncoding => {
                if metadata.icc_profile.is_none()
                    && session
                        .color_encoding(ColorProfileTarget::Original)
                        .is_err()
                {
                    metadata.icc_profile = Some(
                        session
                            .icc_profile(ColorProfileTarget::Original)
                            .map_err(error)?,
                    );
                }
                first = input.first().copied();
            }
            Event::NeedPreviewOutBuffer => session
                .alloc_preview_buffer(PixelFormat::default(), None)
                .map_err(error)?,
            Event::PreviewImage(_) => first = input.first().copied(),
            Event::Frame(_) => break,
            _ => return Err(invalid()),
        }
    }
    let info = session.basic_info().ok_or_else(invalid)?;
    // ReleaseInput at COLOR_ENCODING (or PREVIEW_IMAGE) points to the frame header.
    // LSB first: all_default, two frame_type bits, then is_modular. Default is VarDCT.
    let modular = first.ok_or_else(invalid)? & 0b1001 == 0b1000;
    let kind = if modular && info.uses_original_profile == true.into() {
        ImageEncodingKind::JxlLossless
    } else {
        ImageEncodingKind::JxlLossy
    };
    Ok(Header {
        kind,
        width: info.xsize,
        height: info.ysize,
        alpha: info.alpha_bits > 0,
        metadata,
    })
}

pub(super) fn pixels(data: &[u8]) -> AppResult<Vec<u8>> {
    let decoder = decoder_builder()
        .pixel_format(PixelFormat {
            num_channels: 4,
            ..Default::default()
        })
        .build()
        .map_err(error)?;
    let (_, rgba) = decoder.decode_with::<u8>(data).map_err(error)?;
    Ok(rgba)
}

fn write_box(out: &mut Vec<u8>, id: &[u8; 4], prefix: &[u8], payload: &[u8]) -> AppResult<()> {
    let n = u32::try_from(8 + prefix.len() + payload.len()).map_err(error)?;
    out.extend(n.to_be_bytes());
    out.extend(id);
    out.extend(prefix);
    out.extend(payload);
    Ok(())
}

pub fn encode(
    img: &DecodedImage,
    m: &ImageMetadata,
    lossless: bool,
    distance: f32,
) -> AppResult<Vec<u8>> {
    let alpha = validate(img)?;
    if !lossless && !(0.1..=15.0).contains(&distance) {
        return Err(error("Invalid distance"));
    }
    let mut encoder = encoder_builder()
        .has_alpha(alpha)
        .lossless(lossless)
        .quality(if lossless { 0.0 } else { distance })
        .color_encoding(ColorEncoding::Srgb)
        .use_container(false)
        .build()
        .map_err(error)?;
    let packed;
    let frame = if alpha {
        EncoderFrame::new(&img.rgba).num_channels(4)
    } else {
        packed = rgb(img);
        EncoderFrame::new(&packed).num_channels(3)
    };
    let encoded = encoder
        .encode_frame(&frame, img.width, img.height)
        .map_err(error)?;
    let stream = unpack(&encoded, &mut ImageMetadata::default())?;
    let mut out = SIGNATURE.to_vec();
    write_box(&mut out, b"ftyp", &[], b"jxl \0\0\0\0jxl ")?;
    if let Some(x) = &m.xmp {
        write_box(&mut out, b"xml ", &[], x)?
    }
    if let Some(x) = &m.exif {
        write_box(&mut out, b"Exif", &[0; 4], x)?
    }
    // jpegxl-rs 0.17 exposes only structured ColorEncoding (even Custom)
    // and no JxlEncoderSetICCProfile. Keep the original bytes in uuid
    // for PNG restoration; ordinary JXL viewers will use the sRGB header.
    if let Some(x) = &m.icc_profile {
        write_box(&mut out, b"uuid", ICC, x)?
    }
    if let Some(x) = custom(m)? {
        write_box(&mut out, b"uuid", VRC, &x)?
    }
    write_box(&mut out, b"jxlc", &[], &stream)?;
    Ok(out)
}
