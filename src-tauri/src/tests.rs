// End-to-end checks for compress_file: metadata survives, orientation stays right, and the
// original is never lost whichever step fails. Fixtures are built in code.

use super::*;
use crate::metadata::jpeg_metadata_segments;
use std::cell::Cell;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("refinish-test-{}-{}-{}", tag, std::process::id(), nanos));
        fs::create_dir_all(dir.join("trash")).unwrap();
        TempDir(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    /// Files left next to the photo, ignoring the stand-in Trash
    fn listing(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n != "trash")
            .collect();
        names.sort();
        names
    }
    /// Stand-in for the Trash: moves the file into ./trash
    fn trash(&self) -> impl Fn(&Path) -> Result<(), String> + '_ {
        move |p: &Path| fs::rename(p, self.0.join("trash").join(p.file_name().unwrap())).map_err(|e| e.to_string())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn opts(format: &str, quality: u8, keep_metadata: bool) -> CompressOptions {
    CompressOptions { output_format: format.into(), quality, scale_factor: 0, keep_metadata }
}

// 64×32 (landscape as stored) with enough texture that quality matters to the file size
fn pixels() -> DynamicImage {
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 32, |x, y| {
        image::Rgb([(x * 4) as u8, (y * 8) as u8, ((x * 7 + y * 13) % 256) as u8])
    }))
}

// Minimal little-endian TIFF: Make, Orientation, Copyright in IFD0
fn exif_tiff(orientation: u16) -> Vec<u8> {
    let mut t = b"II*\0".to_vec();
    t.extend(8u32.to_le_bytes());
    t.extend(3u16.to_le_bytes());
    let entry = |tag: u16, kind: u16, count: u32, value: u32| {
        let mut e = tag.to_le_bytes().to_vec();
        e.extend(kind.to_le_bytes());
        e.extend(count.to_le_bytes());
        e.extend(value.to_le_bytes());
        e
    };
    t.extend(entry(0x010F, 2, 5, 50)); // Make → "SONY\0" at 50
    t.extend(entry(0x0112, 3, 1, orientation as u32)); // Orientation, inline
    t.extend(entry(0x8298, 2, 12, 55)); // Copyright → "Arnav Lande\0" at 55
    t.extend(0u32.to_le_bytes()); // no next IFD
    t.extend(b"SONY\0Arnav Lande\0");
    t
}

fn icc(len: usize, space: &[u8; 4]) -> Vec<u8> {
    let mut p: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    p[16..20].copy_from_slice(space);
    p
}

const XMP: &[u8] = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF><rdf:Description tiff:Orientation="8" xmp:Rating="5" xmp:Label="Green"/></rdf:RDF></x:xmpmeta>"#;

fn seg(marker: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len = 2 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut s = vec![0xFF, marker];
    s.extend((len as u16).to_be_bytes());
    parts.iter().for_each(|p| s.extend_from_slice(p));
    s
}

fn splice(jpeg: &[u8], segs: &[Vec<u8>]) -> Vec<u8> {
    let at = if jpeg[2..4] == [0xFF, 0xE0] { 4 + u16::from_be_bytes([jpeg[4], jpeg[5]]) as usize } else { 2 };
    let mut out = jpeg[..at].to_vec();
    segs.iter().for_each(|s| out.extend_from_slice(s));
    out.extend_from_slice(&jpeg[at..]);
    out
}

struct CameraJpeg {
    bytes: Vec<u8>,
    exif: Vec<u8>,
    icc: Vec<u8>,
    xmp: Vec<u8>,
    iptc: Vec<u8>,
    mpf: Vec<u8>,
}

// A vertical camera JPEG (orientation 8) carrying EXIF, ICC, XMP, IPTC and a Sony MPF segment
fn camera_jpeg(quality: u8) -> CameraJpeg {
    let exif = seg(0xE1, &[b"Exif\0\0", &exif_tiff(8)]);
    let icc = seg(0xE2, &[b"ICC_PROFILE\0", &[1, 1], &icc(600, b"RGB ")]);
    let xmp = seg(0xE1, &[b"http://ns.adobe.com/xap/1.0/\0", XMP]);
    let iptc = seg(0xED, &[b"Photoshop 3.0\0", b"8BIM\x04\x04\0\0\0\0\0\x05\x1c\x02\x78\0\0"]);
    let mpf = seg(0xE2, &[b"MPF\0", b"II*\0 pretend preview offsets"]);
    let bytes = splice(
        &encode_jpeg(&pixels(), quality).unwrap(),
        &[exif.clone(), mpf.clone(), icc.clone(), xmp.clone(), iptc.clone()],
    );
    CameraJpeg { bytes, exif, icc, xmp, iptc, mpf }
}

type Blob = Option<Vec<u8>>;

/// (ICC, EXIF, XMP, dimensions) as image's own decoder reads them back
fn decoder_metadata(path: &Path) -> (Blob, Blob, Blob, (u32, u32)) {
    let bytes = fs::read(path).unwrap();
    let mut d = ImageReader::new(Cursor::new(&bytes)).with_guessed_format().unwrap().into_decoder().unwrap();
    let icc = d.icc_profile().unwrap();
    let exif = d.exif_metadata().unwrap();
    let xmp = d.xmp_metadata().unwrap();
    (icc, exif, xmp, d.dimensions())
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn jpeg_keep_copies_metadata_byte_for_byte_and_trashes_original() {
    let dir = TempDir::new("keep");
    let src = camera_jpeg(100);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src.bytes).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("original", 80, true), &dir.trash());
    assert!(r.success, "{:?}", r);
    assert!(r.compressed_size < r.original_size);

    let out = fs::read(&photo).unwrap();
    // Everything but MPF, in source order, byte for byte
    assert_eq!(
        jpeg_metadata_segments(&out),
        vec![src.exif.clone(), src.icc.clone(), src.xmp.clone(), src.iptc.clone()]
    );
    assert!(!contains(&out, &src.mpf));
    // Orientation tag kept, so the pixels stay as stored: still 64×32
    assert_eq!(image::load_from_memory(&out).unwrap().dimensions(), (64, 32));
    // Original went to the Trash intact; nothing left behind next to the photo
    assert_eq!(fs::read(dir.0.join("trash/photo.jpg")).unwrap(), src.bytes);
    assert_eq!(dir.listing(), vec!["photo.jpg"]);
}

#[test]
fn jpeg_strip_keeps_only_colour_profile_and_rotates_upright() {
    let dir = TempDir::new("strip");
    let src = camera_jpeg(100);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src.bytes).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("original", 80, false), &dir.trash());
    assert!(r.success, "{:?}", r);

    let out = fs::read(&photo).unwrap();
    assert_eq!(jpeg_metadata_segments(&out), vec![src.icc.clone()]);
    // No tag to rotate it any more, so the pixels were rotated: orientation 8 → 32×64
    assert_eq!(image::load_from_memory(&out).unwrap().dimensions(), (32, 64));
}

#[test]
fn jpeg_to_webp_and_png_keep_metadata_with_upright_pixels() {
    for format in ["webp", "png"] {
        let dir = TempDir::new(format);
        let src = camera_jpeg(100);
        let photo = dir.path("photo.jpg");
        fs::write(&photo, &src.bytes).unwrap();

        let r = compress_file(photo.to_str().unwrap(), &opts(format, 80, true), &dir.trash());
        assert!(r.success, "{}: {:?}", format, r);
        let out = dir.path(&format!("photo.{}", format));
        assert_eq!(dir.listing(), vec![format!("photo.{}", format)]);
        assert!(dir.0.join("trash/photo.jpg").exists());

        let (icc_out, exif_out, xmp_out, dims) = decoder_metadata(&out);
        assert_eq!(icc_out.as_deref(), Some(&src.icc[18..]), "{} ICC", format);
        let exif_out = exif_out.unwrap_or_else(|| panic!("{} lost EXIF", format));
        assert!(contains(&exif_out, b"Arnav Lande"), "{} EXIF copyright", format);
        // Pixels rotated upright, and both EXIF and XMP now say "normal"
        assert_eq!(dims, (32, 64), "{} dims", format);
        assert_eq!(Orientation::from_exif_chunk(&exif_out), Some(Orientation::NoTransforms));
        let xmp_out = xmp_out.unwrap_or_else(|| panic!("{} lost XMP", format));
        assert!(contains(&xmp_out, br#"tiff:Orientation="1""#) && contains(&xmp_out, br#"xmp:Rating="5""#));
    }
}

#[test]
fn png_with_large_profile_to_jpeg_splits_profile_across_segments() {
    let dir = TempDir::new("png2jpg");
    let profile = icc(70_000, b"RGB ");
    let mut png = Vec::new();
    let mut enc = image::codecs::png::PngEncoder::new(&mut png);
    enc.set_icc_profile(profile.clone()).unwrap();
    enc.set_exif_metadata(exif_tiff(1)).unwrap();
    let img = pixels().to_rgb8();
    enc.write_image(img.as_raw(), 64, 32, image::ExtendedColorType::Rgb8).unwrap();
    let photo = dir.path("art.png");
    fs::write(&photo, &png).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("jpg", 80, true), &dir.trash());
    assert!(r.success, "{:?}", r);
    let out = dir.path("art.jpg");
    let icc_segments = jpeg_metadata_segments(&fs::read(&out).unwrap())
        .into_iter()
        .filter(|s| s[1] == 0xE2)
        .count();
    assert_eq!(icc_segments, 2);
    let (icc_out, exif_out, _, _) = decoder_metadata(&out);
    assert_eq!(icc_out, Some(profile));
    assert_eq!(exif_out, Some(exif_tiff(1)));
}

#[test]
fn cmyk_profile_is_dropped_because_pixels_come_out_rgb() {
    let jpeg = splice(
        &encode_jpeg(&pixels(), 90).unwrap(),
        &[seg(0xE2, &[b"ICC_PROFILE\0", &[1, 1], &icc(300, b"CMYK")])],
    );
    let meta = decode_with_metadata(&jpeg, true).unwrap().meta;
    assert!(meta.icc.is_none());
    assert_eq!(meta.embed_in_jpeg(&encode_jpeg(&pixels(), 80).unwrap()).unwrap(), encode_jpeg(&pixels(), 80).unwrap());
}

#[test]
fn converting_never_overwrites_an_existing_file() {
    let dir = TempDir::new("noclobber");
    let src = camera_jpeg(100);
    fs::write(dir.path("photo.jpg"), &src.bytes).unwrap();
    fs::write(dir.path("photo.webp"), b"someone else's file").unwrap();

    let r = compress_file(dir.path("photo.jpg").to_str().unwrap(), &opts("webp", 80, true), &dir.trash());
    assert!(!r.success);
    assert!(r.error.unwrap().contains("already exists"));
    assert_eq!(fs::read(dir.path("photo.jpg")).unwrap(), src.bytes);
    assert_eq!(fs::read(dir.path("photo.webp")).unwrap(), b"someone else's file");
}

#[test]
fn original_is_put_back_when_the_final_rename_fails() {
    let dir = TempDir::new("putback");
    let src = camera_jpeg(100);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src.bytes).unwrap();

    // Trash the original, then sabotage the swap by removing the finished temp file
    let trash = dir.trash();
    let sabotage = |p: &Path| {
        trash(p)?;
        fs::remove_file(dir.path(".photo.jpg.tmp")).map_err(|e| e.to_string())
    };
    let r = compress_file(photo.to_str().unwrap(), &opts("original", 80, true), &sabotage);
    assert!(!r.success);
    assert!(r.error.as_deref().unwrap().contains("put back"), "{:?}", r.error);
    assert_eq!(fs::read(&photo).unwrap(), src.bytes);
    assert_eq!(dir.listing(), vec!["photo.jpg"]);
}

#[test]
fn trash_failure_leaves_original_untouched() {
    let dir = TempDir::new("trashfail");
    let src = camera_jpeg(100);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src.bytes).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("original", 80, true), &|_| Err("no Trash here".into()));
    assert!(!r.success);
    assert_eq!(fs::read(&photo).unwrap(), src.bytes);
    assert_eq!(dir.listing(), vec!["photo.jpg"]);
}

#[test]
fn result_that_is_not_smaller_leaves_original_alone() {
    let dir = TempDir::new("bigger");
    let src = camera_jpeg(40);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src.bytes).unwrap();

    let trashed = Cell::new(false);
    let r = compress_file(photo.to_str().unwrap(), &opts("original", 100, true), &|_| {
        trashed.set(true);
        Ok(())
    });
    assert!(r.success && r.compressed_size == r.original_size, "{:?}", r);
    assert!(!trashed.get());
    assert_eq!(fs::read(&photo).unwrap(), src.bytes);
    assert_eq!(dir.listing(), vec!["photo.jpg"]);
}

#[test]
fn cli_copies_metadata_only_when_asked() {
    let dir = TempDir::new("cli");
    let src = camera_jpeg(100);
    let input = dir.path("in.jpg");
    fs::write(&input, &src.bytes).unwrap();

    compress_jpeg_to(&input, &dir.path("plain.jpg"), 80, false).unwrap();
    assert!(jpeg_metadata_segments(&fs::read(dir.path("plain.jpg")).unwrap()).is_empty());

    compress_jpeg_to(&input, &dir.path("kept.jpg"), 80, true).unwrap();
    let kept = fs::read(dir.path("kept.jpg")).unwrap();
    assert_eq!(jpeg_metadata_segments(&kept), vec![src.exif, src.icc, src.xmp, src.iptc]);
    // Neither mode rotates: callers splicing segments back rely on stored orientation
    for f in ["plain.jpg", "kept.jpg"] {
        assert_eq!(image::open(dir.path(f)).unwrap().dimensions(), (64, 32));
    }
    assert_eq!(fs::read(&input).unwrap(), src.bytes);
}

// A plain 64×32 PNG with `chunks` (type, data) inserted right after IHDR
fn png_with_chunks(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut png = Vec::new();
    let img = pixels().to_rgb8();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(img.as_raw(), 64, 32, image::ExtendedColorType::Rgb8)
        .unwrap();
    let after_ihdr = 8 + 12 + 13;
    let mut out = png[..after_ihdr].to_vec();
    for (kind, data) in chunks {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend_from_slice(*kind);
        out.extend_from_slice(data);
        let mut h = crc32fast::Hasher::new();
        h.update(*kind);
        h.update(data);
        out.extend(h.finalize().to_be_bytes());
    }
    out.extend_from_slice(&png[after_ihdr..]);
    out
}

fn uncompressed_xmp_itxt(xmp: &[u8]) -> Vec<u8> {
    let mut d = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
    d.extend_from_slice(xmp);
    d
}

#[test]
fn strip_writes_output_even_when_it_is_not_smaller() {
    let dir = TempDir::new("strip-bigger");
    let src = splice(&encode_jpeg(&pixels(), 40).unwrap(), &[seg(0xE1, &[b"Exif\0\0", &exif_tiff(1)])]);
    let photo = dir.path("photo.jpg");
    fs::write(&photo, &src).unwrap();

    // q100 re-encode of a q40 file comes out bigger, but the EXIF must still go
    let r = compress_file(photo.to_str().unwrap(), &opts("original", 100, false), &dir.trash());
    assert!(r.success, "{:?}", r);
    assert!(r.compressed_size >= r.original_size, "fixture should not shrink: {:?}", r);
    let out = fs::read(&photo).unwrap();
    assert!(jpeg_metadata_segments(&out).is_empty());
    assert!(!contains(&out, b"Arnav Lande"));
    assert!(dir.0.join("trash/photo.jpg").exists());

    // Nothing to strip: the not-smaller guard still leaves the file alone
    let bare = encode_jpeg(&pixels(), 40).unwrap();
    fs::write(&photo, &bare).unwrap();
    let r = compress_file(photo.to_str().unwrap(), &opts("original", 100, false), &|_| Err("must not trash".into()));
    assert!(r.success && r.compressed_size == r.original_size, "{:?}", r);
    assert_eq!(fs::read(&photo).unwrap(), bare);
}

#[test]
fn png_to_jpeg_with_oversize_exif_rotates_pixels_instead() {
    let dir = TempDir::new("big-exif");
    let mut exif = exif_tiff(8);
    exif.resize(70_000, 0); // padding after the IFD data, as big maker notes would add
    let photo = dir.path("shot.png");
    fs::write(&photo, png_with_chunks(&[(b"eXIf", exif)])).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("jpg", 80, true), &dir.trash());
    assert!(r.success, "{:?}", r);
    assert!(r.warning.as_deref().unwrap_or("").contains("EXIF too large"), "{:?}", r);
    let out = dir.path("shot.jpg");
    let (_, exif_out, _, dims) = decoder_metadata(&out);
    assert!(exif_out.is_none());
    // The tag couldn't come along, so the pixels were turned upright: orientation 8 → 32×64
    assert_eq!(dims, (32, 64));
}

#[test]
fn png_to_jpeg_with_large_xmp_uses_extended_xmp() {
    let dir = TempDir::new("big-xmp");
    let body = format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF><rdf:Description xmp:Rating="5" crs:History="{}"/></rdf:RDF></x:xmpmeta>"#,
        "h".repeat(150_000)
    );
    let xmp = format!("<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>{}<?xpacket end=\"w\"?>", body);
    let photo = dir.path("edit.png");
    fs::write(&photo, png_with_chunks(&[(b"iTXt", uncompressed_xmp_itxt(xmp.as_bytes()))])).unwrap();

    let r = compress_file(photo.to_str().unwrap(), &opts("jpg", 80, true), &dir.trash());
    assert!(r.success && r.warning.is_none(), "{:?}", r);

    let segs = jpeg_metadata_segments(&fs::read(dir.path("edit.jpg")).unwrap());
    let guid: String = crate::metadata::md5(body.as_bytes()).iter().map(|b| format!("{:02X}", b)).collect();
    let main = segs.iter().find(|s| s[4..].starts_with(b"http://ns.adobe.com/xap/1.0/\0")).unwrap();
    assert!(contains(main, format!(r#"xmpNote:HasExtendedXMP="{}""#, guid).as_bytes()));

    // Reassemble the extension segments from their offsets: it must be the whole packet
    let mut whole = vec![0u8; body.len()];
    let ext: Vec<_> = segs.iter().filter(|s| s[4..].starts_with(b"http://ns.adobe.com/xmp/extension/\0")).collect();
    assert_eq!(ext.len(), 3);
    for s in ext {
        let p = &s[4 + 35..];
        assert_eq!(&p[..32], guid.as_bytes());
        assert_eq!(u32::from_be_bytes(p[32..36].try_into().unwrap()) as usize, body.len());
        let offset = u32::from_be_bytes(p[36..40].try_into().unwrap()) as usize;
        whole[offset..offset + p.len() - 40].copy_from_slice(&p[40..]);
    }
    assert_eq!(whole, body.as_bytes());
}

#[test]
fn unreadable_metadata_is_skipped_not_fatal() {
    // iTXt claiming zlib compression over bytes that aren't zlib
    let mut bad_xmp = b"XML:com.adobe.xmp\0\x01\x00\0\0".to_vec();
    bad_xmp.extend_from_slice(b"definitely not zlib");
    for keep in [true, false] {
        let dir = TempDir::new("bad-xmp");
        let photo = dir.path("art.png");
        fs::write(&photo, png_with_chunks(&[(b"iTXt", bad_xmp.clone())])).unwrap();

        let r = compress_file(photo.to_str().unwrap(), &opts("jpg", 80, keep), &dir.trash());
        assert!(r.success, "keep={}: {:?}", keep, r);
        assert!(dir.path("art.jpg").exists());
        // Only keep mode promised the XMP, so only it says it couldn't
        assert_eq!(r.warning.as_deref() == Some("Couldn't read the XMP, so it wasn't kept"), keep, "{:?}", r);
    }
}

#[test]
fn md5_matches_known_digests() {
    let hex = |d: &[u8]| crate::metadata::md5(d).iter().map(|b| format!("{:02x}", b)).collect::<String>();
    assert_eq!(hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(hex(b"The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
    assert_eq!(hex(&[b'a'; 1000]), "cabe45dcc9ae5b66ba86600cca6b8ba8");
}
