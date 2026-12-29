use super::*;
use ::jxl_codec::{Channels, Quality};
use jxl_codec_sys as sys;
use std::{
    borrow::Cow,
    mem::MaybeUninit,
    ptr::{self, NonNull},
};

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

fn pixel_format(channels: Channels) -> sys::JxlPixelFormat {
    sys::JxlPixelFormat {
        num_channels: channels.count(),
        data_type: sys::JXL_TYPE_UINT8,
        endianness: sys::JXL_NATIVE_ENDIAN,
        align: 0,
    }
}

fn check(status: sys::JxlDecoderStatus) -> AppResult<()> {
    if status == sys::JXL_DEC_SUCCESS {
        Ok(())
    } else {
        Err(invalid())
    }
}

struct Decoder<'a> {
    handle: NonNull<sys::JxlDecoder>,
    input: &'a [u8],
}

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        unsafe { sys::JxlDecoderDestroy(self.handle.as_ptr()) }
    }
}

impl<'a> Decoder<'a> {
    fn new(input: &'a [u8], events: sys::JxlDecoderStatus) -> AppResult<Self> {
        let handle = NonNull::new(unsafe { sys::JxlDecoderCreate(ptr::null()) })
            .ok_or_else(|| error("Cannot allocate JPEG XL decoder"))?;
        let decoder = Self { handle, input };
        // The decoder borrows input until ReleaseInput or destruction.
        unsafe {
            check(sys::JxlDecoderSubscribeEvents(handle.as_ptr(), events))?;
            check(sys::JxlDecoderSetInput(
                handle.as_ptr(),
                input.as_ptr(),
                input.len(),
            ))?;
        }
        Ok(decoder)
    }

    fn expect(&mut self, event: sys::JxlDecoderStatus) -> AppResult<()> {
        if unsafe { sys::JxlDecoderProcessInput(self.handle.as_ptr()) } == event {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    fn basic_info(&mut self) -> AppResult<sys::JxlBasicInfo> {
        self.expect(sys::JXL_DEC_BASIC_INFO)?;
        let mut info = MaybeUninit::uninit();
        let info = unsafe {
            check(sys::JxlDecoderGetBasicInfo(
                self.handle.as_ptr(),
                info.as_mut_ptr(),
            ))?;
            info.assume_init()
        };
        if info.have_animation != 0 || info.bits_per_sample > 8 || info.alpha_bits > 8 {
            return Err(AppError::Unsupported(
                "Animated or high bit depth JXL".into(),
            ));
        }
        rgba_len(info.xsize, info.ysize)?;
        Ok(info)
    }

    fn embedded_icc(&self) -> AppResult<Option<Vec<u8>>> {
        let dec = self.handle.as_ptr();
        let target = sys::JXL_COLOR_PROFILE_TARGET_ORIGINAL;
        // For structured color, libjxl would synthesize an ICC absent from the file.
        unsafe {
            if sys::JxlDecoderGetColorAsEncodedProfile(dec, target, ptr::null_mut())
                == sys::JXL_DEC_SUCCESS
            {
                return Ok(None);
            }
            let mut size = 0;
            check(sys::JxlDecoderGetICCProfileSize(dec, target, &mut size))?;
            let mut icc = vec![0; size];
            check(sys::JxlDecoderGetColorAsICCProfile(
                dec,
                target,
                icc.as_mut_ptr(),
                size,
            ))?;
            Ok(Some(icc))
        }
    }
}

fn decompress_boxes(bytes: &[u8], m: &mut ImageMetadata) -> AppResult<()> {
    let decoder = Decoder::new(bytes, sys::JXL_DEC_BOX | sys::JXL_DEC_BOX_COMPLETE)?;
    let dec = decoder.handle.as_ptr();
    unsafe {
        check(sys::JxlDecoderSetDecompressBoxes(dec, 1))?;
        sys::JxlDecoderCloseInput(dec);
    }
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match unsafe { sys::JxlDecoderProcessInput(dec) } {
            sys::JXL_DEC_SUCCESS => return Ok(()),
            sys::JXL_DEC_BOX => {}
            _ => return Err(invalid()),
        }
        let mut id = [0u8; 4];
        check(unsafe { sys::JxlDecoderGetBoxType(dec, id.as_mut_ptr().cast(), 1) })?;
        if !matches!(&id, b"Exif" | b"xml " | b"uuid") {
            continue;
        }
        data.clear();
        loop {
            // Release the buffer before reading or reusing it, even on decode errors.
            let (status, unused) = unsafe {
                check(sys::JxlDecoderSetBoxBuffer(
                    dec,
                    chunk.as_mut_ptr(),
                    chunk.len(),
                ))?;
                (
                    sys::JxlDecoderProcessInput(dec),
                    sys::JxlDecoderReleaseBoxBuffer(dec),
                )
            };
            let used = chunk.len().checked_sub(unused).ok_or_else(invalid)?;
            data.try_reserve(used).map_err(error)?;
            data.extend_from_slice(&chunk[..used]);
            match status {
                sys::JXL_DEC_BOX_NEED_MORE_OUTPUT if used != 0 => continue,
                sys::JXL_DEC_BOX_COMPLETE => break,
                _ => return Err(invalid()),
            }
        }
        metadata_box(m, &id, &data)?;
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
    let mut preview;
    let mut decoder = Decoder::new(
        &stream,
        sys::JXL_DEC_BASIC_INFO
            | sys::JXL_DEC_COLOR_ENCODING
            | sys::JXL_DEC_PREVIEW_IMAGE
            | sys::JXL_DEC_FRAME,
    )?;
    let dec = decoder.handle.as_ptr();
    let info = decoder.basic_info()?;
    decoder.expect(sys::JXL_DEC_COLOR_ENCODING)?;
    if metadata.icc_profile.is_none() {
        metadata.icc_profile = decoder.embedded_icc()?;
    }
    if info.have_preview != 0 {
        decoder.expect(sys::JXL_DEC_NEED_PREVIEW_OUT_BUFFER)?;
        preview = vec![0u8; rgba_len(info.preview.xsize, info.preview.ysize)?];
        // The preview allocation outlives the decoder on every return path.
        check(unsafe {
            sys::JxlDecoderSetPreviewOutBuffer(
                dec,
                &pixel_format(Channels::Rgba),
                preview.as_mut_ptr().cast(),
                preview.len(),
            )
        })?;
        decoder.expect(sys::JXL_DEC_PREVIEW_IMAGE)?;
    }

    // Only COLOR_ENCODING (or PREVIEW_IMAGE) leaves the frame header unread.
    // FRAME validates it, but the public JxlFrameHeader omits the encoding.
    let remaining = unsafe { sys::JxlDecoderReleaseInput(dec) };
    let offset = decoder
        .input
        .len()
        .checked_sub(remaining)
        .ok_or_else(invalid)?;
    let frame = &decoder.input[offset..];
    let first = *frame.first().ok_or_else(invalid)?;
    unsafe {
        check(sys::JxlDecoderSetInput(dec, frame.as_ptr(), frame.len()))?;
        sys::JxlDecoderCloseInput(dec);
    }
    decoder.expect(sys::JXL_DEC_FRAME)?;
    // LSB first: all_default, two frame_type bits, then is_modular. Default is VarDCT.
    let modular = first & 0b1001 == 0b1000;
    let kind = if modular && info.uses_original_profile != 0 {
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
    let mut rgba;
    let mut decoder = Decoder::new(data, sys::JXL_DEC_BASIC_INFO | sys::JXL_DEC_FULL_IMAGE)?;
    let dec = decoder.handle.as_ptr();
    unsafe { sys::JxlDecoderCloseInput(dec) };
    let info = decoder.basic_info()?;
    decoder.expect(sys::JXL_DEC_NEED_IMAGE_OUT_BUFFER)?;
    rgba = vec![0u8; rgba_len(info.xsize, info.ysize)?];
    // The decoder checks the supplied length and is dropped before the buffer.
    check(unsafe {
        sys::JxlDecoderSetImageOutBuffer(
            dec,
            &pixel_format(Channels::Rgba),
            rgba.as_mut_ptr().cast(),
            rgba.len(),
        )
    })?;
    decoder.expect(sys::JXL_DEC_FULL_IMAGE)?;
    decoder.expect(sys::JXL_DEC_SUCCESS)?;
    drop(decoder);
    Ok(rgba)
}

struct Encoder(NonNull<sys::JxlEncoder>);

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { sys::JxlEncoderDestroy(self.0.as_ptr()) }
    }
}

fn bitstream(img: &DecodedImage, channels: Channels, quality: Quality) -> AppResult<Vec<u8>> {
    let packed;
    let samples = if channels.has_alpha() {
        &img.rgba
    } else {
        packed = rgb(img);
        &packed
    };

    let encoder = Encoder(
        NonNull::new(unsafe { sys::JxlEncoderCreate(ptr::null()) })
            .ok_or_else(|| error("Cannot allocate JPEG XL encoder"))?,
    );
    let enc = encoder.0.as_ptr();
    let check = |status| {
        if status == sys::JXL_ENC_SUCCESS {
            Ok(())
        } else {
            Err(error(format!("JPEG XL encoder error {}", unsafe {
                sys::JxlEncoderGetError(enc)
            })))
        }
    };
    // The encoder owns the frame settings. Input samples stay live through CloseInput.
    unsafe {
        let mut info = MaybeUninit::zeroed();
        sys::JxlEncoderInitBasicInfo(info.as_mut_ptr());
        let mut info = info.assume_init();
        info.xsize = img.width;
        info.ysize = img.height;
        info.uses_original_profile = i32::from(quality == Quality::Lossless);
        if channels.has_alpha() {
            info.num_extra_channels = 1;
            info.alpha_bits = 8;
        }
        check(sys::JxlEncoderSetBasicInfo(enc, &info))?;
        let mut color = MaybeUninit::zeroed();
        sys::JxlColorEncodingSetToSRGB(color.as_mut_ptr(), 0);
        check(sys::JxlEncoderSetColorEncoding(enc, color.as_ptr()))?;

        let settings = sys::JxlEncoderFrameSettingsCreate(enc, ptr::null());
        if settings.is_null() {
            return Err(error("Cannot allocate JPEG XL frame settings"));
        }
        // The verification gate checks channel presence even for fully opaque RGBA.
        check(sys::JxlEncoderFrameSettingsSetOption(
            settings,
            sys::JXL_ENC_FRAME_SETTING_STRIP_ALPHA,
            0,
        ))?;
        match quality {
            Quality::Lossless => check(sys::JxlEncoderSetFrameLossless(settings, 1))?,
            Quality::Distance(d) => check(sys::JxlEncoderSetFrameDistance(settings, d))?,
        }
        check(sys::JxlEncoderAddImageFrame(
            settings,
            &pixel_format(channels),
            samples.as_ptr().cast(),
            samples.len(),
        ))?;
        sys::JxlEncoderCloseInput(enc);
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let mut next = chunk.as_mut_ptr();
        let mut available = chunk.len();
        let status = unsafe { sys::JxlEncoderProcessOutput(enc, &mut next, &mut available) };
        let written = chunk.len() - available;
        out.extend_from_slice(&chunk[..written]);
        match status {
            sys::JXL_ENC_SUCCESS => return Ok(out),
            sys::JXL_ENC_NEED_MORE_OUTPUT if written != 0 => continue,
            _ => check(status)?,
        }
    }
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
    let channels = if alpha { Channels::Rgba } else { Channels::Rgb };
    let quality = if lossless {
        Quality::Lossless
    } else {
        Quality::Distance(distance)
    };
    let encoded = bitstream(img, channels, quality)?;
    let stream = unpack(&encoded, &mut ImageMetadata::default())?;
    let mut out = SIGNATURE.to_vec();
    write_box(&mut out, b"ftyp", &[], b"jxl \0\0\0\0jxl ")?;
    if let Some(x) = &m.xmp {
        write_box(&mut out, b"xml ", &[], x)?
    }
    if let Some(x) = &m.exif {
        write_box(&mut out, b"Exif", &[0; 4], x)?
    }
    // PNG restoration requires byte-exact ICC data even for profiles libjxl
    // would normalize or reject. Viewers use the sRGB codestream header.
    if let Some(x) = &m.icc_profile {
        write_box(&mut out, b"uuid", ICC, x)?
    }
    if let Some(x) = custom(m)? {
        write_box(&mut out, b"uuid", VRC, &x)?
    }
    write_box(&mut out, b"jxlc", &[], &stream)?;
    Ok(out)
}
