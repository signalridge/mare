use super::*;

#[test]
fn the_header_is_enough_and_garbage_has_no_size() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut img = image::RgbaImage::new(7, 3);
    img.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let mut png = png.into_inner();
    // the pixel data is broken (it wouldn't decode): the size is still known
    let n = png.len();
    for b in &mut png[n - 20..n - 12] {
        *b ^= 0xff;
    }
    let broken: Source = Source::Bytes(png.into());
    assert_eq!(dimensions(&broken), Some((7, 3)));
    assert!(
        image::load_from_memory(match &broken {
            Source::Bytes(b) => b,
            Source::Path(_) | Source::Resource(_) => unreachable!(),
        })
        .is_err()
    );
    assert_eq!(dimensions(&Source::Bytes(b"not a picture at all".to_vec().into())), None);
    assert_eq!(dimensions(&Source::Path("/no/such/picture.png".into())), None);
}

#[test]
fn oversized_bytes_and_bounded_jpeg_header_probing_do_not_unboundedly_read() {
    let huge_bytes = vec![0u8; MAX_FILE as usize + 1];
    assert_eq!(dimensions(&Source::Bytes(huge_bytes.into())), None);

    // 1. Multi-megabyte fake JPEG with corrupt byte right after first APP0 must stop within HEADER_INITIAL_BYTES.
    let mut bad_jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
    bad_jpg.resize(2 * 1024 * 1024, 0x00);
    let (out_bad, read_bad) = probe_reader_dimensions(std::io::Cursor::new(&bad_jpg), bad_jpg.len() as u64);
    assert_eq!(out_bad, ParseOutcome::Invalid);
    assert!(read_bad <= HEADER_INITIAL_BYTES, "corrupt JPEG read {read_bad} > {HEADER_INITIAL_BYTES}");

    // 2. Multi-megabyte chain of valid APP0 markers with no SOF must stop at HEADER_MAX_BYTES without reading 2 MiB.
    let mut chained = vec![0xff, 0xd8];
    while chained.len() < 2 * 1024 * 1024 {
        chained.extend_from_slice(&[0xff, 0xe0, 0xff, 0xff]);
        chained.resize(chained.len() + (0xffff - 2), 0x00);
    }
    let (out_chain, read_chain) = probe_reader_dimensions(std::io::Cursor::new(&chained), chained.len() as u64);
    assert_eq!(out_chain, ParseOutcome::BudgetExceeded);
    assert_eq!(read_chain, HEADER_MAX_BYTES, "reader must cap reads at HEADER_MAX_BYTES");
}

fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[test]
fn large_png_extended_webp_and_large_appn_jpeg_succeed_within_header_budget() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();

    // 1. Valid 12x34 PNG with >4 KiB valid tEXt chunk (proper keyword\0value + IEEE CRC32) before IDAT.
    let mut base_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(12, 34))
        .write_to(&mut base_png, image::ImageFormat::Png)
        .unwrap();
    let base_png = base_png.into_inner();
    let mut text_payload = b"Comment\0".to_vec();
    text_payload.resize(text_payload.len() + 16 * 1024, b'x');
    let crc = png_crc32(b"tEXt", &text_payload);
    let mut fat_png = base_png[..33].to_vec();
    fat_png.extend_from_slice(&(text_payload.len() as u32).to_be_bytes());
    fat_png.extend_from_slice(b"tEXt");
    fat_png.extend_from_slice(&text_payload);
    fat_png.extend_from_slice(&crc.to_be_bytes());
    fat_png.extend_from_slice(&base_png[33..]);
    let decoded_png = image::load_from_memory(&fat_png).expect("large-tEXt PNG must decode with image crate");
    assert_eq!((decoded_png.width(), decoded_png.height()), (12, 34));
    let (out_png, read_png) = probe_reader_dimensions(std::io::Cursor::new(&fat_png), fat_png.len() as u64);
    assert_eq!(out_png, ParseOutcome::Found((12, 34)));
    assert!(read_png <= HEADER_INITIAL_BYTES, "PNG IHDR should read <= 4 KiB, read {read_png}");

    // 2. Valid 160x120 extended WebP (VP8X) with real >4 KiB image chunk + trailing EXIF & XMP chunks.
    let mut rng: u32 = 0x1234_5678;
    let grad = image::RgbaImage::from_fn(160, 120, |_, _| {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        let [r, g, b, _] = rng.to_le_bytes();
        image::Rgba([r, g, b, 255])
    });
    let mut base_webp = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(grad).write_to(&mut base_webp, image::ImageFormat::WebP).unwrap();
    let base_webp = base_webp.into_inner();
    assert!(base_webp.len() > HEADER_INITIAL_BYTES, "gradient WebP chunk must place EXIF/XMP past 4 KiB");
    let mut webp = Vec::new();
    webp.extend_from_slice(b"RIFF");
    webp.extend_from_slice(&0u32.to_le_bytes());
    webp.extend_from_slice(b"WEBP");
    webp.extend_from_slice(b"VP8X");
    webp.extend_from_slice(&10u32.to_le_bytes());
    webp.extend_from_slice(&[0x0c, 0, 0, 0]); // EXIF (0x08) | XMP (0x04)
    webp.extend_from_slice(&159u32.to_le_bytes()[..3]); // width - 1 = 159 -> 160
    webp.extend_from_slice(&119u32.to_le_bytes()[..3]); // height - 1 = 119 -> 120
    webp.extend_from_slice(&base_webp[12..]);
    if !webp.len().is_multiple_of(2) {
        webp.push(0);
    }
    let exif = b"II*\x00\x08\x00\x00\x00\x00\x00\x00\x00";
    webp.extend_from_slice(b"EXIF");
    webp.extend_from_slice(&(exif.len() as u32).to_le_bytes());
    webp.extend_from_slice(exif);
    let xmp = b"<?xpacket begin=''?><x:xmpmeta/><?xpacket end='r'?>";
    webp.extend_from_slice(b"XMP ");
    webp.extend_from_slice(&(xmp.len() as u32).to_le_bytes());
    webp.extend_from_slice(xmp);
    if !xmp.len().is_multiple_of(2) {
        webp.push(0);
    }
    let riff_len = (webp.len() - 8) as u32;
    webp[4..8].copy_from_slice(&riff_len.to_le_bytes());
    let decoded_webp = image::load_from_memory(&webp).expect("extended VP8X WebP must decode with image crate");
    assert_eq!((decoded_webp.width(), decoded_webp.height()), (160, 120));
    let (out_webp, read_webp) = probe_reader_dimensions(std::io::Cursor::new(&webp), webp.len() as u64);
    assert_eq!(out_webp, ParseOutcome::Found((160, 120)));
    assert!(read_webp <= HEADER_INITIAL_BYTES, "VP8X WebP should read <= 4 KiB, read {read_webp}");

    // 3. Valid 16x24 JPEG with >512 KiB of valid APP1 segments before SOF0 must yield BudgetExceeded
    // (not permanently negative-cached Invalid).
    let mut real_jpg = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::new(16, 24))
        .write_to(&mut real_jpg, image::ImageFormat::Jpeg)
        .unwrap();
    let real_jpg = real_jpg.into_inner();
    let mut big_jpg = vec![0xff, 0xd8];
    for _ in 0..10 {
        let seg_payload = 60 * 1024usize;
        big_jpg.extend_from_slice(&[0xff, 0xe1]);
        big_jpg.extend_from_slice(&((seg_payload + 2) as u16).to_be_bytes());
        big_jpg.resize(big_jpg.len() + seg_payload, b'A');
    }
    big_jpg.extend_from_slice(&real_jpg[2..]);
    let decoded_jpg = image::load_from_memory(&big_jpg).expect("large APP1 JPEG must decode with image crate");
    assert_eq!((decoded_jpg.width(), decoded_jpg.height()), (16, 24));
    let (out_jpg, read_jpg) = probe_reader_dimensions(std::io::Cursor::new(&big_jpg), big_jpg.len() as u64);
    assert_eq!(out_jpg, ParseOutcome::BudgetExceeded);
    assert_eq!(read_jpg, HEADER_MAX_BYTES);

    let jpg_path = dir.path().join("big-exif.jpg");
    std::fs::write(&jpg_path, &big_jpg).unwrap();
    let jpg_s = jpg_path.to_string_lossy().into_owned();
    let jpg_src = Source::Path(jpg_s.clone());
    let jpg_rx = crate::image::tests::subscribe_path_events(&jpg_s);
    let first = lookup_nonblocking(&jpg_src);
    assert!(
        matches!(first, Lookup::Pending | Lookup::BudgetExceeded),
        "first lookup must be Pending or already finished as BudgetExceeded, got {first:?}"
    );
    if first == Lookup::Pending {
        jpg_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), Duration::from_secs(5));
    }
    assert_eq!(lookup_nonblocking(&jpg_src), Lookup::BudgetExceeded);
}

#[test]
fn negative_header_cache_recovers_on_overwrite_and_never_caches_transient_errors() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _wake_reset = crate::image::DelayedWakeResetGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(5);

    // 1. Injected PermissionDenied flows through production classify_open_error_is_deterministic,
    //    enters backoff with explicit attempt/pending state checks, and recovers via delayed wake.
    let transient_path = dir.path().join("transient.png");
    let transient_s = transient_path.to_string_lossy().into_owned();
    let transient_src = Source::Path(transient_s.clone());
    let transient_rx = crate::image::tests::subscribe_path_events(&transient_s);
    let wake_rx = crate::image::tests::subscribe_delayed_wake();
    let mut png4 = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(4, 4)).write_to(&mut png4, image::ImageFormat::Png).unwrap();
    std::fs::write(&transient_path, png4.into_inner()).unwrap();

    for expected_attempt in 1..=3u8 {
        crate::image::fail_next_open_with(&transient_s, ErrorKind::PermissionDenied);
        assert_eq!(lookup_nonblocking(&transient_src), Lookup::Pending);
        let ev =
            transient_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderTransient(_)), timeout);
        assert_eq!(ev, crate::image::tests::TestEvent::HeaderTransient(expected_attempt));
    }

    // Explicitly prove entry is in backoff state (attempt 3, remaining > 0) BEFORE retry fires.
    let (attempts, rem) = header_backoff_state(&transient_s).expect("must be in backoff after attempt 3");
    assert_eq!(attempts, 3);
    assert!(!rem.is_zero());
    assert_eq!(
        lookup_nonblocking(&transient_src),
        Lookup::Pending,
        "during backoff window lookup_nonblocking must remain Pending/unsettled, not Ready(None)"
    );

    // Wait for scheduled backoff wakeup, then re-probe clean disk file once.
    wake_rx.recv_timeout(timeout);
    assert!(header_backoff_state(&transient_s).is_none(), "backoff deadline must have expired on wake");
    assert_eq!(lookup_nonblocking(&transient_src), Lookup::Pending);
    transient_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
    assert_eq!(
        lookup_nonblocking(&transient_src),
        Lookup::Ready(Some((4, 4))),
        "transient header probe must recover after backoff"
    );

    // 2. Full FileStamp-identical overwrite (same len, modified, ino, ctime) recovers strictly via sample hash.
    let mut png2 = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::new(5, 6)).write_to(&mut png2, image::ImageFormat::Png).unwrap();
    let png2 = png2.into_inner();
    let same_path = dir.path().join("same-full-stamp.png");
    let same_s = same_path.to_string_lossy().into_owned();
    let same_src = Source::Path(same_s.clone());
    let same_rx = crate::image::tests::subscribe_path_events(&same_s);
    let same_len_bad = vec![0x00u8; png2.len()];
    std::fs::write(&same_path, &same_len_bad).unwrap();
    let fixed_stamp = crate::image::source_stamp(&same_src).expect("initial file stamp");
    let _stamp_guard = crate::image::override_stamp_for_test(&same_s, fixed_stamp);

    assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
    same_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
    assert_eq!(lookup_nonblocking(&same_src), Lookup::Ready(None));
    let stamp_before = crate::image::source_stamp(&same_src).expect("before stamp");

    std::fs::write(&same_path, &png2).unwrap();
    let stamp_after = crate::image::source_stamp(&same_src).expect("after stamp");
    assert_eq!(stamp_before, stamp_after, "full FileStamp must stay identical to exercise sample hash");

    std::thread::sleep(CHECK_COOLDOWN + Duration::from_millis(5));
    assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
    same_rx.recv_until(
        |ev| matches!(ev, crate::image::tests::TestEvent::HeaderRecheckDone(RevalidateResult::Changed)),
        timeout,
    );
    assert_eq!(lookup_nonblocking(&same_src), Lookup::Pending);
    same_rx.recv_until(|ev| matches!(ev, crate::image::tests::TestEvent::HeaderDone), timeout);
    assert_eq!(
        lookup_nonblocking(&same_src),
        Lookup::Ready(Some((5, 6))),
        "full-stamp-identical overwrite must recover via single-handle sample hash"
    );
}
