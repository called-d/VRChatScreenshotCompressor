use std::fs;
use tempfile::tempdir;
use vrchat_screenshot_compressor::{formats::*, types::*};

const FORMATS: [OutputFormat; 2] = [OutputFormat::WebP, OutputFormat::Jxl];

fn image() -> DecodedImage {
    let mut rgba: Vec<_> = (0..1024u32)
        .flat_map(|i| {
            [
                (i * 7) as u8,
                (i / 3) as u8,
                (i / 4) as u8,
                if i % 5 == 0 { 80 } else { 255 },
            ]
        })
        .collect();
    rgba[..4].copy_from_slice(&[123, 45, 67, 0]);
    DecodedImage {
        width: 32,
        height: 32,
        rgba,
        has_alpha: true,
    }
}

#[test]
fn codec_headers_and_transparent_rgb() {
    let dir = tempdir().unwrap();
    for format in FORMATS {
        for mode in [CompressionMode::Lossless, CompressionMode::Lossy] {
            let p = dir.path().join("image").with_extension(format.extension());
            let img = image();
            let b = encode_image(
                &img,
                &ImageMetadata::default(),
                &CompressOptions {
                    format,
                    mode,
                    ..Default::default()
                },
            )
            .unwrap();
            fs::write(&p, &b).unwrap();
            let (decoded, _, kind) = decode_image(&p).unwrap();
            assert_eq!(kind.is_lossy(), mode == CompressionMode::Lossy, "{kind:?}");
            assert!(decoded.has_alpha);
            if mode == CompressionMode::Lossless {
                assert_eq!(decoded.rgba[..4], [123, 45, 67, 0]);
                assert!(decoded == img);
            }
            if format == OutputFormat::Jxl {
                let pos = b.windows(4).position(|s| s == b"jxlc").unwrap();
                fs::write(&p, &b[pos + 4..]).unwrap();
                assert_eq!(probe_image(&p).unwrap(), kind);
                assert!(decode_image(&p).unwrap().0 == decoded);
            }
        }
    }
}
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use vrchat_screenshot_compressor::{metadata::*, pipeline::*, recycle_bin::*};

fn exif(big: bool) -> Vec<u8> {
    let short = |n: u16| {
        if big {
            n.to_be_bytes()
        } else {
            n.to_le_bytes()
        }
    };
    let long = |n: u32| {
        if big {
            n.to_be_bytes()
        } else {
            n.to_le_bytes()
        }
    };
    let mut b = if big { b"MM".to_vec() } else { b"II".to_vec() };
    b.extend(short(42));
    b.extend(long(8));
    b.extend(short(1));
    b.extend(short(0x8769));
    b.extend(short(4));
    b.extend(long(1));
    b.extend(long(26));
    b.extend(long(0));
    b.extend(short(3));
    for (tag, ty, n, offset) in [(0x9003, 2, 20, 68), (0x920a, 5, 1, 88), (0x829d, 5, 1, 96)] {
        b.extend(short(tag));
        b.extend(short(ty));
        b.extend(long(n));
        b.extend(long(offset));
    }
    b.extend(long(0));
    b.extend(b"2026:12:01 02:03:04\0");
    for n in [350, 10, 28, 10] {
        b.extend(long(n))
    }
    b
}

fn metadata() -> ImageMetadata {
    let xmp = r#"<rdf:RDF><rdf:Description vrc:WorldID="wrld_123" vrc:WorldDisplayName="夜 &amp; &#x661F; &lt;&#65;&gt;" vrc:AuthorID='usr_123' xmp:CreateDate="2020-01-02T03:04:05Z"><dc:creator><rdf:Seq><rdf:li>A &quot;B&quot; &apos;C&apos;</rdf:li></rdf:Seq></dc:creator><xmp:CreatorTool>VRChat</xmp:CreatorTool></rdf:Description></rdf:RDF>"#;
    let t = PngTextChunk {
        kind: PngTextKind::Text,
        keyword: "Description".into(),
        text: "VRCX café".into(),
        compression_flag: 0,
        compression_method: 0,
        language_tag: String::new(),
        translated_keyword: String::new(),
    };
    let z = PngTextChunk {
        kind: PngTextKind::Ztxt,
        keyword: "Author".into(),
        compression_flag: 1,
        ..t.clone()
    };
    let i = PngTextChunk {
        kind: PngTextKind::Itxt,
        keyword: "Comment".into(),
        language_tag: "ja".into(),
        translated_keyword: "コメント".into(),
        text: "テスト".into(),
        ..z.clone()
    };
    ImageMetadata {
        xmp: Some(xmp.as_bytes().to_vec()),
        exif: Some(exif(false)),
        icc_profile: Some((0..251).collect()),
        png_text_chunks: vec![t, z, i],
        orig_sha256: None,
    }
}

fn fixture(dir: &Path) -> PathBuf {
    let path = dir.join("VRChat_2026-12-27_23-59-24.425_32x32.png");
    fs::write(
        &path,
        png_codec::encode(&image(), &metadata(), true).unwrap(),
    )
    .unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1691234567))
        .unwrap();
    path
}

fn options(format: OutputFormat) -> CompressOptions {
    CompressOptions {
        format,
        force: true,
        original_action: OriginalFileAction::Delete,
        ..Default::default()
    }
}
fn restore() -> RestoreOptions {
    RestoreOptions {
        recycle_lookup: false,
        original_action: OriginalFileAction::Delete,
        ..Default::default()
    }
}
fn one(s: BatchSummary) {
    assert!(
        s.errors.is_empty() && s.failed == 0 && s.converted == 1,
        "{s:?}"
    )
}
fn records(dir: &Path) -> Vec<MetadataJsonlRecord> {
    fs::read_to_string(dir.join("metadata.jsonl"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}
fn times(p: &Path) -> (SystemTime, SystemTime) {
    let m = fs::metadata(p).unwrap();
    (m.created().unwrap(), m.modified().unwrap())
}

#[test]
fn lossless_pipeline_is_bit_exact_and_preserves_both_times() {
    for f in FORMATS {
        let d = tempdir().unwrap();
        let p = fixture(d.path());
        let before = times(&p);
        let out = p.with_extension(f.extension());
        one(run_compress(std::slice::from_ref(&p), &options(f), None, None).unwrap());
        assert!(!p.exists());
        assert_eq!(before, times(&out));
        assert!(decode_image(&out).unwrap().0 == image());
        one(run_restore(&[out], &restore(), None, None).unwrap());
        assert_eq!(before, times(&p));
        let (img, m, _) = decode_image(&p).unwrap();
        assert!(img == image());
        assert_eq!(m, metadata());
        assert_eq!(records(d.path())[0].mode, "lossless");
    }
}

#[test]
fn two_stage_metadata_and_index() {
    for f in FORMATS {
        let d = tempdir().unwrap();
        let p = fixture(d.path());
        let original_bytes = fs::metadata(&p).unwrap().len();
        let out = p.with_extension(f.extension());
        let mut o = options(f);
        one(run_compress(std::slice::from_ref(&p), &o, None, None).unwrap());
        let initial = records(d.path()).remove(0);
        assert_eq!(initial.orig_bytes, original_bytes);
        assert_eq!(initial.orig_sha256.as_ref().unwrap().len(), 64);
        assert_eq!(initial.mode, "lossless");
        assert!(initial.captured_at.starts_with("2026-12-01T02:03:04"));
        let v = initial.vrc.as_ref().unwrap();
        assert_eq!(v.world_id.as_deref(), Some("wrld_123"));
        assert_eq!(v.world_name.as_deref(), Some("夜 & 星 <A>"));
        assert_eq!(v.author_id.as_deref(), Some("usr_123"));
        assert_eq!(v.author_name.as_deref(), Some("A \"B\" 'C'"));
        assert_eq!(v.creator_tool.as_deref(), Some("VRChat"));
        assert_eq!(
            initial.png_text.as_ref().unwrap()["Description"],
            "VRCX café"
        );
        assert_eq!(initial.exif.as_ref().unwrap().focal_length_mm, Some(35.0));
        assert_eq!(initial.exif.as_ref().unwrap().f_number, Some(2.8));
        assert_eq!(initial.exif, parse_exif(&exif(true)));
        o.mode = CompressionMode::Lossy;
        one(run_compress(std::slice::from_ref(&out), &o, None, None).unwrap());
        let mut expected = metadata();
        expected.orig_sha256 = initial.orig_sha256.clone();
        assert_eq!(read_metadata_only(&out).unwrap().0, expected);
        let second = records(d.path()).remove(0);
        assert_eq!(second.mode, "lossy");
        assert_eq!(second.orig_bytes, initial.orig_bytes);
        assert_eq!(second.orig_sha256, initial.orig_sha256);
        assert_eq!(second.vrc, initial.vrc);
        let mut partial = second.clone();
        partial.orig_bytes = 1;
        partial.orig_sha256 = None;
        partial.vrc = None;
        partial.exif = None;
        partial.png_text = None;
        upsert_metadata_jsonl(d.path(), &[partial]).unwrap();
        assert_eq!(records(d.path()), vec![second]);
        let mut r = restore();
        r.original_action = OriginalFileAction::Keep;
        one(run_restore(std::slice::from_ref(&out), &r, None, None).unwrap());
        assert_eq!(read_metadata_only(&p).unwrap().0, metadata());
        assert_eq!(records(d.path())[0].mode, "restored_from_lossy");
        fs::remove_file(&p).unwrap();
        r.keep_metadata = false;
        one(run_restore(&[out], &r, None, None).unwrap());
        assert_eq!(decode_image(&p).unwrap().1, ImageMetadata::default());
    }
}

fn skipped(p: &Path, o: &CompressOptions, reason: SkipReason) {
    let s = run_compress(
        &[p.to_owned()],
        o,
        Some(Arc::new(move |ev| {
            assert!(
                matches!(ev.outcome,FileOutcome::Skipped{reason:r} if r==reason),
                "{ev:?}"
            )
        })),
        None,
    )
    .unwrap();
    assert_eq!(s.skipped, 1);
    if reason == SkipReason::OutputConflict {
        assert!(!s.warnings.is_empty())
    }
}
#[test]
fn lossy_sources_and_same_format() {
    for f in FORMATS {
        let d = tempdir().unwrap();
        let p = fixture(d.path());
        let q = p.with_extension(f.extension());
        let mut o = options(f);
        one(run_compress(&[p], &o, None, None).unwrap());
        skipped(&q, &o, SkipReason::AlreadyTargetFormat);
        o.mode = CompressionMode::Lossy;
        o.original_action = OriginalFileAction::Keep;
        let original = fs::read(&q).unwrap();
        one(run_compress(std::slice::from_ref(&q), &o, None, None).unwrap());
        assert_eq!(
            fs::read(q.with_extension(format!("original.{}", f.extension()))).unwrap(),
            original
        );
        for target in FORMATS {
            o.format = target;
            for mode in [CompressionMode::Lossless, CompressionMode::Lossy] {
                o.mode = mode;
                skipped(&q, &o, SkipReason::LossyInputSkipped);
            }
        }
    }
}

#[test]
fn dry_run_conflicts_and_size_guard() {
    for f in FORMATS {
        let d = tempdir().unwrap();
        let p = d.path().join("tiny.PNG");
        let img = DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
            has_alpha: false,
        };
        let b = png_codec::encode(&img, &Default::default(), false).unwrap();
        fs::write(&p, &b).unwrap();
        let out = p.with_extension(f.extension());
        let mut o = options(f);
        o.dry_run = true;
        skipped(&p, &o, SkipReason::DryRun);
        o.dry_run = false;
        o.force = false;
        skipped(&p, &o, SkipReason::SizeNotReduced);
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        assert_eq!(fs::read(&p).unwrap(), b);
        fs::write(&out, b"do not overwrite").unwrap();
        o.force = true;
        skipped(&p, &o, SkipReason::OutputConflict);
        assert_eq!(fs::read(&out).unwrap(), b"do not overwrite");
        fs::remove_file(&out).unwrap();
        let tmp = out.with_extension(format!("{}.tmp", f.extension()));
        fs::write(&tmp, b"owned by another worker").unwrap();
        let index_tmp = d.path().join("metadata.jsonl.tmp");
        fs::write(&index_tmp, b"stale").unwrap();
        one(run_compress(&[p], &o, None, None).unwrap());
        assert_eq!(fs::read(&tmp).unwrap(), b"owned by another worker");
        assert_eq!(fs::read(index_tmp).unwrap(), b"stale");
        assert_eq!(records(d.path()).len(), 1);
        assert!(decode_image(&out).unwrap().0 == img);
    }
}

#[test]
fn indexing_is_idempotent_and_recovers_valid_lines() {
    let d = tempdir().unwrap();
    let p = fixture(d.path());
    let before = (times(&p), fs::read(&p).unwrap());
    let index =
        || one(run_index(&[d.path().to_owned()], &IndexOptions::default(), None, None).unwrap());
    index();
    let file = d.path().join("metadata.jsonl");
    let rows = fs::read(&file).unwrap();
    index();
    assert_eq!(fs::read(&file).unwrap(), rows);
    let mut writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
    writer.write_all(b"{broken\n").unwrap();
    drop(writer);
    upsert_metadata_jsonl(d.path(), &[]).unwrap();
    assert_eq!(fs::read(&file).unwrap(), rows);
    assert!(
        fs::read_dir(d.path())
            .unwrap()
            .any(|f| f.unwrap().path().extension().unwrap() == "bak")
    );
    assert_eq!(before, (times(&p), fs::read(&p).unwrap()));
}

#[test]
fn recycle_headers_and_thumbnail() {
    let path = r"C:\写真\VRChat.png";
    let wide: Vec<_> = path.encode_utf16().chain(Some(0)).collect();
    for version in [1u64, 2] {
        let mut b = version.to_le_bytes().to_vec();
        b.extend(456u64.to_le_bytes());
        b.extend(133000000000000000u64.to_le_bytes());
        if version == 2 {
            b.extend((wide.len() as u32).to_le_bytes())
        }
        for w in &wide {
            b.extend(w.to_le_bytes())
        }
        if version == 1 {
            b.resize(544, 0)
        }
        let e = parse_recycle_i_file(&b).unwrap();
        assert_eq!(e.original_path, Path::new(path));
        assert_eq!(e.original_size, 456);
        assert_eq!(e.deleted_filetime, 133000000000000000);
        assert!(parse_recycle_i_file(&b[..b.len() - 1]).is_none());
    }
    let a = image();
    let mut b = a.clone();
    for c in &mut b.rgba {
        *c = c.saturating_sub(3)
    }
    let thumb = compute_thumbnail_16x16(&a);
    assert!(thumbnails_similar(&thumb, &compute_thumbnail_16x16(&b)));
    b.rgba.fill(255);
    assert!(!thumbnails_similar(&thumb, &compute_thumbnail_16x16(&b)));
}

#[test]
fn cancellation_finishes_started_files_and_indexes_only_those() {
    let dir = tempdir().unwrap();
    let source = fixture(dir.path());
    for i in 0..15 {
        fs::copy(&source, dir.path().join(format!("{i}.png"))).unwrap();
    }
    let scan = scan_uncompressed_pngs(dir.path()).unwrap();
    assert_eq!(scan.files.len(), 16);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let events = Arc::new(Mutex::new(vec![]));
    let e = events.clone();
    let s = run_compress(
        &scan.files,
        &options(OutputFormat::WebP),
        Some(Arc::new(move |ev| {
            flag.store(true, Ordering::Release);
            e.lock().unwrap().push(ev.completed)
        })),
        Some(cancel),
    )
    .unwrap();
    assert!((1..=4).contains(&s.converted), "{s:?}");
    assert_eq!(
        *events.lock().unwrap(),
        (1..=s.converted).collect::<Vec<_>>()
    );
    assert_eq!(records(dir.path()).len(), s.converted);
    assert_eq!(
        scan_uncompressed_pngs(dir.path()).unwrap().files.len(),
        16 - s.converted
    );
}
#[test]
fn png_color_types_transparency_and_compressed_xmp() {
    use png::{BitDepth::*, ColorType::*};
    let d = tempdir().unwrap();
    let p = d.path().join("sample.png");
    let cases: &[(_, _, &[u8], _, _)] = &[
        (Rgb, Eight, &[23, 24, 25], [23, 24, 25, 255], false),
        (Rgba, Eight, &[23, 24, 25, 255], [23, 24, 25, 255], true),
        (Grayscale, One, &[128], [255, 255, 255, 255], false),
        (Grayscale, Four, &[32], [34, 34, 34, 255], false),
        (GrayscaleAlpha, Eight, &[200, 0], [200, 200, 200, 0], true),
        (Indexed, One, &[128], [123, 45, 67, 0], true),
    ];
    for &(color, depth, data, expected, alpha) in cases {
        let mut b = Vec::new();
        let mut encoder = png::Encoder::new(&mut b, 1, 1);
        encoder.set_color(color);
        encoder.set_depth(depth);
        if color == Indexed {
            encoder.set_palette(&[255, 255, 255, 123, 45, 67]);
            encoder.set_trns(&[255, 0]);
        }
        let mut w = encoder.write_header().unwrap();
        w.write_image_data(data).unwrap();
        w.finish().unwrap();
        fs::write(&p, b).unwrap();
        let img = decode_image(&p).unwrap().0;
        assert_eq!(img.rgba, expected);
        assert_eq!(img.has_alpha, alpha);
    }
    let mut b = Vec::new();
    let mut enc = png::Encoder::new(&mut b, 1, 1);
    enc.set_color(Grayscale);
    enc.set_depth(Sixteen);
    enc.write_header()
        .unwrap()
        .write_image_data(&[255, 1])
        .unwrap();
    fs::write(&p, b).unwrap();
    assert!(matches!(decode_image(&p), Err(AppError::Unsupported(_))));
    let mut m = metadata();
    let xmp = m.xmp.take().unwrap();
    let mut t = m.png_text_chunks.pop().unwrap();
    t.keyword = "XML:com.adobe.xmp".into();
    t.text = String::from_utf8(xmp.clone()).unwrap();
    m.png_text_chunks.push(t);
    let b = png_codec::encode(&image(), &m, true).unwrap();
    fs::write(&p, &b).unwrap();
    assert_eq!(read_metadata_only(&p).unwrap().0.xmp, Some(xmp));
    fs::write(p.with_extension("webp"), b).unwrap();
    assert!(matches!(
        probe_image(&p.with_extension("webp")),
        Err(AppError::Unsupported(_))
    ));
}

#[test]
fn rejects_animated_webp_and_bad_padding() {
    let d = tempdir().unwrap();
    let p = d.path().join("x.webp");
    let mut b = webp_codec::encode(&image(), &metadata(), true, 85.0).unwrap();
    assert_eq!(b[20], 0x3c);
    b[20] |= 2;
    fs::write(&p, &b).unwrap();
    assert!(matches!(probe_image(&p), Err(AppError::Unsupported(_))));
    b[20] &= !2;
    let icc = b.windows(4).position(|w| w == b"ICCP").unwrap();
    b[icc + 8 + 251] = 1;
    fs::write(&p, b).unwrap();
    assert!(matches!(probe_image(&p), Err(AppError::WebP(_))));
}

#[test]
fn split_jxl_codestream_and_lossless_transcoding() {
    let d = tempdir().unwrap();
    let p = d.path().join("test.jxl");
    let b = jxl_codec::encode(&image(), &metadata(), true, 1.0).unwrap();
    let start = b.windows(4).position(|s| s == b"jxlc").unwrap();
    let stream = &b[start + 4..];
    let (left, right) = stream.split_at(stream.len() / 2);
    let mut split = b[..start - 4].to_vec();
    for (index, part) in [(0u32, left), (0x80000001, right)] {
        split.extend((part.len() as u32 + 12).to_be_bytes());
        split.extend(b"jxlp");
        split.extend(index.to_be_bytes());
        split.extend(part);
    }
    fs::write(&p, split).unwrap();
    assert_eq!(probe_image(&p).unwrap(), ImageEncodingKind::JxlLossless);
    let webp = p.with_extension("webp");
    one(run_compress(
        std::slice::from_ref(&p),
        &options(OutputFormat::WebP),
        None,
        None,
    )
    .unwrap());
    assert_eq!(probe_image(&webp).unwrap(), ImageEncodingKind::WebPLossless);
    one(run_compress(&[webp], &options(OutputFormat::Jxl), None, None).unwrap());
    let (img, m, _) = decode_image(&p).unwrap();
    assert!(img == image());
    assert_eq!(m, metadata());
}

#[test]
fn filename_dates_xmp_fallback_and_sort_order() {
    let d = tempdir().unwrap();
    let png = png_codec::encode(&image(), &metadata(), false).unwrap();
    for name in [
        "VRChat_2025-12-31_20-11-23.400_32x32.png",
        "VRChat_32x32_2024-02-29_10-09-08.123.png",
    ] {
        fs::write(d.path().join(name), &png).unwrap();
    }
    for name in ["b.png", "a.png"] {
        let m=ImageMetadata{xmp:Some(br#"<rdf:Description photoshop:DateCreated='2024-01-01T11:12:13+09:00' dc:creator="A &amp; B"/>"#.to_vec()),..Default::default()};
        fs::write(
            d.path().join(name),
            png_codec::encode(&image(), &m, true).unwrap(),
        )
        .unwrap();
    }
    let s = run_index(&[d.path().to_owned()], &IndexOptions::default(), None, None).unwrap();
    assert_eq!(s.converted, 4);
    let r = records(d.path());
    assert_eq!(r[0].file, "a.png");
    assert_eq!(r[1].file, "b.png");
    assert_eq!(r[0].captured_at, "2024-01-01T11:12:13+09:00");
    assert_eq!(
        r[0].vrc.as_ref().unwrap().author_name.as_deref(),
        Some("A & B")
    );
    assert!(r[2].captured_at.starts_with("2024-02-29T10:09:08.123"));
    assert!(r[3].captured_at.starts_with("2025-12-31T20:11:23.400"));
    assert!(r[3].vrc.is_none() && r[3].exif.is_none() && r[3].png_text.is_none());
}
#[test]
fn external_jxl_compressed_boxes() {
    use ::jxl_codec::{Channels, EncodeOptions, Image, Metadata, MetadataKind, Quality, Samples};
    let mut m = metadata();
    m.xmp.as_mut().unwrap().extend([b' '; 16384]);
    let boxes = [
        Metadata {
            // MetadataKind::Exif always writes a zero TIFF offset.
            kind: MetadataKind::Other(*b"Exif"),
            data: [b"\0\0\0\x06Exif\0\0".as_slice(), m.exif.as_ref().unwrap()].concat(),
        },
        Metadata {
            kind: MetadataKind::Xmp,
            data: m.xmp.clone().unwrap(),
        },
        Metadata {
            kind: MetadataKind::Other(*b"uuid"),
            data: [
                b"VRCSCOMP-ICCP-01".as_slice(),
                m.icc_profile.as_ref().unwrap(),
            ]
            .concat(),
        },
    ];
    let b = ::jxl_codec::encode(
        &Image::new(1, 1, Channels::Rgb, Samples::U8(&[11, 21, 31])),
        &EncodeOptions {
            quality: Quality::Lossless,
            metadata: &boxes,
            compress_metadata: true,
            ..Default::default()
        },
    )
    .unwrap();
    let brob = b.windows(8).position(|t| t == b"brobxml ").unwrap();
    let d = tempdir().unwrap();
    let p = d.path().join("external.jxl");
    fs::write(&p, &b).unwrap();
    let (img, read, kind) = decode_image(&p).unwrap();
    assert_eq!(kind, ImageEncodingKind::JxlLossless);
    assert_eq!(img.rgba, [11, 21, 31, 255]);
    assert_eq!(read.exif, m.exif);
    assert_eq!(read.xmp, m.xmp);
    assert_eq!(read.icc_profile, m.icc_profile);

    // Keep the outer container intact but truncate the Brotli payload.
    let mut truncated = b;
    let size = u32::from_be_bytes(truncated[brob - 4..brob].try_into().unwrap());
    truncated.remove(brob - 4 + size as usize - 1);
    truncated[brob - 4..brob].copy_from_slice(&(size - 1).to_be_bytes());
    fs::write(&p, truncated).unwrap();
    assert!(probe_image(&p).is_err());
}

#[test]
fn jxl_preserves_opaque_alpha_channel_and_rgb_channel_count() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("opaque.jxl");
    let mut img = image();
    for pixel in img.rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    for alpha in [true, false] {
        img.has_alpha = alpha;
        for lossless in [true, false] {
            let bytes = jxl_codec::encode(&img, &ImageMetadata::default(), lossless, 1.0).unwrap();
            fs::write(&path, bytes).unwrap();
            let (decoded, _, kind) = decode_image(&path).unwrap();
            assert_eq!(kind.is_lossy(), !lossless);
            assert_eq!(decoded.has_alpha, alpha);
            let (pixels, _) = decoded.rgba.as_chunks::<4>();
            assert!(pixels.iter().all(|pixel| pixel[3] == 255));
            if lossless {
                assert_eq!(decoded.rgba, img.rgba);
            }
        }
    }
}

#[test]
fn external_jxl_distinguishes_structured_color_from_embedded_icc() {
    use ::jxl_codec::{Channels, Color, DecodeOptions, EncodeOptions, Image, Quality, Samples};
    let dir = tempdir().unwrap();
    let path = dir.path().join("external.jxl");
    let pixels = image().rgba;
    let mut img = Image::new(32, 32, Channels::Rgba, Samples::U8(&pixels));
    let mut options = EncodeOptions {
        quality: Quality::Distance(2.0),
        ..Default::default()
    };
    let srgb = ::jxl_codec::encode(&img, &options).unwrap();
    assert!(srgb.starts_with(b"\xff\x0a"));
    fs::write(&path, &srgb).unwrap();
    assert_eq!(probe_image(&path).unwrap(), ImageEncodingKind::JxlLossy);
    assert_eq!(decode_image(&path).unwrap().1.icc_profile, None);

    let icc = ::jxl_codec::decode(&srgb, &DecodeOptions::default())
        .unwrap()
        .color
        .icc
        .unwrap();
    // Lossy encoding can replace an sRGB ICC with structured color fields.
    options.quality = Quality::Lossless;
    img.color = Color::Icc(&icc);
    let b = ::jxl_codec::encode(&img, &options).unwrap();
    assert!(b.starts_with(b"\xff\x0a"));
    fs::write(&path, b).unwrap();
    assert_eq!(probe_image(&path).unwrap(), ImageEncodingKind::JxlLossless);
    let (decoded, metadata, _) = decode_image(&path).unwrap();
    assert_eq!(metadata.icc_profile, Some(icc));
    assert_eq!(decoded.rgba, pixels);
}

#[test]
fn jxl_lossless_multi_buffer_output_and_truncated_input() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("noise.jxl");
    let mut seed = 17u32;
    let img = DecodedImage {
        width: 128,
        height: 128,
        rgba: (0..128 * 128 * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            })
            .collect(),
        has_alpha: true,
    };
    let b = jxl_codec::encode(&img, &ImageMetadata::default(), true, 0.0).unwrap();
    assert!(b.len() > 16 * 1024);
    fs::write(&path, &b).unwrap();
    assert!(decode_image(&path).unwrap().0 == img);
    let start = b.windows(4).position(|s| s == b"jxlc").unwrap() + 4;
    fs::write(&path, &b[start..b.len() - 1]).unwrap();
    assert!(decode_image(&path).is_err());
}

#[test]
fn retain_source_if_output_disappears_before_cleanup() {
    let d = tempdir().unwrap();
    let p = fixture(d.path());
    let before = fs::read(&p).unwrap();
    let out = p.with_extension("webp");
    let mut o = options(OutputFormat::WebP);
    o.write_jsonl = false;
    let s = run_compress(
        std::slice::from_ref(&p),
        &o,
        Some(Arc::new(move |_| {
            fs::remove_file(&out).unwrap();
        })),
        None,
    )
    .unwrap();
    assert_eq!(s.errors.len(), 1);
    assert_eq!(fs::read(&p).unwrap(), before);
    assert!(!d.path().join("metadata.jsonl").exists());
}

#[test]
fn vrchat_author_legacy_world_and_prefixed_png_exif() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("actual.png");
    let mut m = metadata();
    m.xmp = Some(r#"<rdf:Description vrc:World="wrld_old"><xmp:Author>撮影者 &amp; Co</xmp:Author></rdf:Description>"#.as_bytes().to_vec());
    m.exif = Some([b"Exif\0\0".as_slice(), &exif(false)].concat());
    fs::write(&p, png_codec::encode(&image(), &m, true).unwrap()).unwrap();
    assert_eq!(read_metadata_only(&p).unwrap().0.exif, Some(exif(false)));
    one(run_index(&[p], &IndexOptions::default(), None, None).unwrap());
    let row = records(dir.path()).remove(0);
    let vrc = row.vrc.unwrap();
    assert_eq!(vrc.author_name.as_deref(), Some("撮影者 & Co"));
    assert_eq!(vrc.world_id.as_deref(), Some("wrld_old"));
    assert_eq!(row.exif.unwrap().focal_length_mm, Some(35.0));
}

#[test]
fn only_explicit_replacement_strips_existing_png_and_plain_png_is_skipped() {
    let dir = tempdir().unwrap();
    let tagged = fixture(dir.path());
    let original = fs::read(&tagged).unwrap();
    let plain = dir.path().join("plain.PNG");
    let bare = png_codec::encode(&image(), &metadata(), false).unwrap();
    fs::write(&plain, &bare).unwrap();
    let run = |o: &RestoreOptions| run_restore(&[dir.path().to_owned()], o, None, None).unwrap();
    let mut o = RestoreOptions {
        keep_metadata: false,
        ..restore()
    };
    assert_eq!(run(&o).skipped, 2);
    o.allow_strip_existing_png = true;
    o.original_action = OriginalFileAction::Keep;
    assert_eq!(run(&o).skipped, 2);
    assert_eq!(fs::read(&tagged).unwrap(), original);
    o.original_action = OriginalFileAction::Delete;
    let summary = run(&o);
    assert_eq!(summary.skipped, 1);
    one(summary);
    assert_eq!(fs::read(&plain).unwrap(), bare);
    assert_eq!(fs::read(&tagged).unwrap(), bare);
    assert_eq!(records(dir.path()).len(), 1);
    assert_eq!(run(&o).skipped, 2);
}

#[test]
fn consecutive_keep_runs_leave_backups_alone() {
    let dir = tempdir().unwrap();
    let p = fixture(dir.path());
    let webp = p.with_extension("webp");
    let mut o = options(OutputFormat::WebP);
    one(run_compress(&[p], &o, None, None).unwrap());
    let original = fs::read(&webp).unwrap();
    o.original_action = OriginalFileAction::Keep;
    o.mode = CompressionMode::Lossy;
    let run = || run_compress(&[dir.path().to_owned()], &o, None, None).unwrap();
    one(run());
    let backup = webp.with_extension("original.webp");
    for name in ["a.vrc-original.PNG", "b.ORIGINAL.png"] {
        fs::write(dir.path().join(name), b"reserved").unwrap();
    }
    let summary = run();
    assert_eq!((summary.total, summary.skipped), (1, 1));
    assert_eq!(fs::read(backup).unwrap(), original);
    assert!(scan_uncompressed_pngs(dir.path()).unwrap().files.is_empty());
    assert_eq!(
        collect_input_files(&[dir.path().to_owned()]).unwrap(),
        [webp]
    );
}

#[test]
fn lossy_history_survives_index_strip_and_lossless_recompression() {
    let dir = tempdir().unwrap();
    let png = fixture(dir.path());
    let webp = png.with_extension("webp");
    let mut o = options(OutputFormat::WebP);
    o.mode = CompressionMode::Lossy;
    one(run_compress(std::slice::from_ref(&png), &o, None, None).unwrap());
    one(run_restore(&[webp], &restore(), None, None).unwrap());
    let check = || assert_eq!(records(dir.path())[0].mode, "restored_from_lossy");
    check();
    one(run_index(
        std::slice::from_ref(&png),
        &IndexOptions::default(),
        None,
        None,
    )
    .unwrap());
    check();
    let strip = RestoreOptions {
        keep_metadata: false,
        allow_strip_existing_png: true,
        ..restore()
    };
    one(run_restore(std::slice::from_ref(&png), &strip, None, None).unwrap());
    check();
    one(run_compress(&[png], &options(OutputFormat::Jxl), None, None).unwrap());
    check();
}

#[test]
fn cancelled_scan_and_enumeration_stop_before_processing() {
    let dir = tempdir().unwrap();
    let png = fixture(dir.path());
    let cancel = Arc::new(AtomicBool::new(true));
    assert!(matches!(
        scan_uncompressed_pngs_cancellable(dir.path(), Some(cancel.clone())),
        Err(AppError::Cancelled)
    ));
    assert!(matches!(
        run_index(
            &[dir.path().to_owned()],
            &IndexOptions::default(),
            None,
            Some(cancel)
        ),
        Err(AppError::Cancelled)
    ));
    assert!(png.exists());
    assert!(!dir.path().join("metadata.jsonl").exists());
}

#[test]
fn directories_and_chunks_are_committed_before_the_next_conversion() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let img = DecodedImage {
        width: 1,
        height: 1,
        has_alpha: false,
        rgba: vec![42, 64, 8, 255],
    };
    let bytes = png_codec::encode(&img, &Default::default(), false).unwrap();
    for i in 0..201 {
        fs::write(a.join(format!("{i:03}.png")), &bytes).unwrap();
    }
    fs::write(b.join("next.png"), &bytes).unwrap();
    let s = run_compress(
        &[dir.path().to_owned()],
        &options(OutputFormat::WebP),
        Some(Arc::new(move |ev| {
            if ev.completed == 201 {
                assert_eq!(records(&a).len(), 200);
                assert!(!a.join("000.png").exists());
                assert_eq!(ev.current_path, a.join("200.png"));
            }
            if ev.completed == 202 {
                assert_eq!(records(&a).len(), 201);
                assert!(!a.join("200.png").exists());
                assert_eq!(ev.current_path, b.join("next.png"));
            }
        })),
        None,
    )
    .unwrap();
    assert!(s.errors.is_empty(), "{s:?}");
    assert_eq!(s.converted, 202);
}

#[test]
fn jsonl_failure_keeps_source_and_long_paths_support_atomic_moves() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("x".repeat(120)).join("y".repeat(120));
    fs::create_dir_all(&folder).unwrap();
    let png = fixture(&folder);
    assert!(png.as_os_str().len() > 260);
    let webp = png.with_extension("webp");
    let index = folder.join("metadata.jsonl");
    fs::create_dir(&index).unwrap();
    let s = run_compress(
        std::slice::from_ref(&png),
        &options(OutputFormat::WebP),
        None,
        None,
    )
    .unwrap();
    assert_eq!(s.errors.len(), 1, "{s:?}");
    assert_eq!(s.errors[0].0, index);
    assert!(png.exists());
    assert_eq!(decode_image(&webp).unwrap().0, image());
    fs::remove_dir(index).unwrap();
    one(run_index(&[webp], &IndexOptions::default(), None, None).unwrap());
}

#[test]
fn drag_and_folder_scans_share_the_pipeline_file_selection() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("2026-11/写真")).unwrap();
    fs::create_dir(root.join("2026-12")).unwrap();
    for name in [
        "a.PNG",
        "b.original.png",
        "c.VRC-ORIGINAL.PNG",
        "d.txt",
        "x.JXL",
        "2026-12/z.png",
        "2026-12/a.PnG",
        "2026-11/写真/a.png",
        "2026-11/d.WeBp",
    ] {
        fs::write(root.join(name), b"abc").unwrap();
    }
    let counts = count_input_files_cancellable(
        &[root.into(), root.join("a.PNG"), root.join("2026-12")],
        None,
    )
    .unwrap();
    assert_eq!(
        counts,
        DragFileCounts {
            png: 4,
            webp: 1,
            jxl: 1,
            warning_count: 0
        }
    );

    let summary = scan_uncompressed_pngs_by_folder(root, None).unwrap();
    let scan = scan_uncompressed_pngs(root).unwrap();
    assert_eq!(summary.root, std::path::absolute(root).unwrap());
    assert_eq!(summary.total_files, scan.files.len());
    assert_eq!(summary.total_bytes, scan.total_bytes);
    assert_eq!(summary.warning_count, 0);
    let rows: Vec<_> = summary
        .folders
        .iter()
        .map(|f| (f.relative_path.as_str(), f.count, f.total_bytes))
        .collect();
    assert_eq!(
        rows,
        [("2026-12", 2, 6), (r"2026-11\写真", 1, 3), ("", 1, 3)]
    );
}

#[test]
fn scan_distinguishes_empty_missing_and_cancelled_inputs() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let missing = root.join("missing");
    assert!(
        scan_uncompressed_pngs_by_folder(root, None)
            .unwrap()
            .folders
            .is_empty()
    );
    let file = fixture(root);
    let inputs = [file.clone(), missing.clone()];
    assert!(matches!(
        count_input_files_cancellable(&inputs, None),
        Err(AppError::Io(_))
    ));
    for path in [&file, &missing] {
        assert!(matches!(
            scan_uncompressed_pngs_by_folder(path, None),
            Err(AppError::Io(_))
        ));
    }
    let cancel = Arc::new(AtomicBool::new(true));
    assert!(matches!(
        count_input_files_cancellable(&inputs, Some(cancel.clone())),
        Err(AppError::Cancelled)
    ));
    assert!(matches!(
        scan_uncompressed_pngs_by_folder(&missing, Some(cancel)),
        Err(AppError::Cancelled)
    ));
}

#[test]
fn inaccessible_subdirectory_is_a_warning_and_does_not_skip_siblings() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    let dir = tempdir().unwrap();
    let hidden = dir.path().join("blocked");
    fs::create_dir(&hidden).unwrap();
    fixture(&hidden);
    let visible = fixture(dir.path());
    let _lock = fs::File::options()
        .read(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&hidden)
        .unwrap();
    let summary = run_index(
        &[dir.path().to_owned()],
        &IndexOptions::default(),
        None,
        None,
    )
    .unwrap();
    assert!(
        summary.warnings.iter().any(|(p, _)| p == &hidden),
        "{summary:?}"
    );
    one(summary);
    assert_eq!(scan_uncompressed_pngs(dir.path()).unwrap().files, [visible]);
    let counts = count_input_files_cancellable(&[dir.path().to_owned()], None).unwrap();
    assert_eq!((counts.png, counts.warning_count), (1, 1));
    let folders = scan_uncompressed_pngs_by_folder(dir.path(), None).unwrap();
    assert_eq!((folders.total_files, folders.warning_count), (1, 1));
    assert!(matches!(
        scan_uncompressed_pngs_by_folder(&hidden, None),
        Err(AppError::Io(_))
    ));
}

#[test]
fn scan_can_be_cancelled_while_traversing_a_directory() {
    let dir = tempdir().unwrap();
    for n in 0..512 {
        fs::write(dir.path().join(format!("{n}.png")), []).unwrap();
    }
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let flag = cancel.clone();
        let scan = scope.spawn(move || {
            tx.send(()).unwrap();
            scan_uncompressed_pngs_cancellable(dir.path(), Some(flag))
        });
        rx.recv().unwrap();
        cancel.store(true, Ordering::Release);
        assert!(matches!(scan.join().unwrap(), Err(AppError::Cancelled)));
    });
}

#[test]
fn edited_lossless_webp_does_not_match_the_old_recycled_png() {
    let dir = tempdir().unwrap();
    let png = fixture(dir.path());
    let webp = png.with_extension("webp");
    let recycled = dir.path().join("$Rold.png");
    fs::copy(&png, &recycled).unwrap();
    one(run_compress(&[png], &options(OutputFormat::WebP), None, None).unwrap());
    let m = read_metadata_only(&webp).unwrap().0;
    assert!(m.orig_sha256.is_some());
    let mut edited = image();
    edited.rgba[0] ^= 1; // Transparent RGB is invisible in the premultiplied thumbnail.
    fs::write(&webp, webp_codec::encode(&edited, &m, true, 85.).unwrap()).unwrap();
    let (current, after, kind) = decode_image(&webp).unwrap();
    let candidate = decode_image(&recycled).unwrap().0;
    assert_eq!(after.orig_sha256, m.orig_sha256);
    assert_eq!(
        compute_thumbnail_16x16(&candidate),
        compute_thumbnail_16x16(&current)
    );
    assert!(!matches_recycle_pixels(&current, kind, &candidate));
    assert!(!matches_recycle_pixels(
        &current,
        ImageEncodingKind::JxlLossless,
        &candidate
    ));
}

#[test]
fn long_shell_path_is_reported_by_name_and_original_is_retained() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("a".repeat(120)).join("b".repeat(120));
    fs::create_dir_all(&folder).unwrap();
    let png = fixture(&folder);
    let before = fs::read(&png).unwrap();
    let o = CompressOptions {
        original_action: OriginalFileAction::Trash,
        ..options(OutputFormat::WebP)
    };
    let s = run_compress(std::slice::from_ref(&png), &o, None, None).unwrap();
    assert_eq!(s.converted, 1);
    assert_eq!(s.errors.len(), 1);
    assert_eq!(s.errors[0].0, png);
    assert!(s.errors[0].1.contains("MAX_PATH"), "{s:?}");
    assert_eq!(fs::read(&png).unwrap(), before);
}
