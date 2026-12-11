// Carries a photo's metadata through Refinish's decode → re-encode round trip.
//
// Decoding to pixels throws away everything that isn't pixels: the colour profile, EXIF
// (capture time, camera, lens, copyright, orientation), XMP (ratings, labels, keywords,
// Lightroom settings) and IPTC (captions, credits). This module reads those from the source
// and writes them into the encoded output.
//
// JPEG → JPEG copies the source's metadata segments byte for byte, so nothing is lost or
// reinterpreted. Other combinations carry what the output container can hold: PNG and WebP
// get the ICC profile, EXIF and XMP. AVIF gets nothing yet (the caller warns about that).

use image::metadata::Orientation;
use image::ImageDecoder;

const EXIF_SIG: &[u8] = b"Exif\0\0";
const XMP_SIG: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_EXT_SIG: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const ICC_SIG: &[u8] = b"ICC_PROFILE\0";
const IPTC_SIG: &[u8] = b"Photoshop 3.0\0";

const APP1: u8 = 0xE1;
const APP2: u8 = 0xE2;
const APP13: u8 = 0xED;

// A JPEG segment's length field is 16 bits and counts itself, so a payload tops out here
const MAX_SEGMENT_PAYLOAD: usize = 0xFFFF - 2;

#[derive(Default, Clone, Debug)]
pub struct Metadata {
    /// The source's own metadata segments (marker and length included, in file order) when it
    /// is a JPEG. JPEG output uses these verbatim.
    jpeg_segments: Vec<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
    /// TIFF stream, without the "Exif\0\0" prefix
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
}

impl Metadata {
    /// Reads metadata from `bytes`, the whole source file, using its already-created decoder.
    pub fn read(bytes: &[u8], decoder: &mut impl ImageDecoder) -> Result<Metadata, String> {
        let err = |what: &str, e: image::ImageError| format!("Cannot read {}: {}", what, e);
        let mut meta = Metadata {
            jpeg_segments: jpeg_metadata_segments(bytes),
            icc: decoder.icc_profile().map_err(|e| err("colour profile", e))?,
            exif: decoder.exif_metadata().map_err(|e| err("EXIF", e))?,
            xmp: decoder.xmp_metadata().map_err(|e| err("XMP", e))?,
        };
        // Pixels always come out as RGB, so a CMYK (or other non-RGB) profile would be wrong
        if meta.icc.as_deref().is_some_and(|icc| !is_rgb_profile(icc)) {
            meta.icc = None;
            meta.jpeg_segments.retain(|s| !is_icc_segment(s));
        }
        Ok(meta)
    }

    /// Only the colour profile: what "strip metadata" keeps, since dropping the profile
    /// changes how the colours look.
    pub fn color_only(self) -> Metadata {
        Metadata {
            jpeg_segments: self.jpeg_segments.into_iter().filter(|s| is_icc_segment(s)).collect(),
            icc: self.icc,
            exif: None,
            xmp: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.jpeg_segments.is_empty() && self.icc.is_none() && self.exif.is_none() && self.xmp.is_none()
    }

    /// Call after rotating the pixels upright, so viewers don't rotate them a second time.
    pub fn clear_orientation(&mut self) {
        if let Some(exif) = self.exif.as_mut() {
            let _ = Orientation::remove_from_exif_chunk(exif);
        }
        if let Some(xmp) = self.xmp.as_mut() {
            clear_xmp_orientation(xmp);
        }
        for seg in &mut self.jpeg_segments {
            let payload = &mut seg[4..];
            if payload.starts_with(EXIF_SIG) {
                let _ = Orientation::remove_from_exif_chunk(&mut payload[EXIF_SIG.len()..]);
            } else if payload.starts_with(XMP_SIG) {
                clear_xmp_orientation(payload);
            }
        }
    }

    /// Inserts the metadata into an encoded JPEG, after its SOI and JFIF APP0 (which must come first).
    pub fn embed_in_jpeg(&self, jpeg: &[u8]) -> Result<Vec<u8>, String> {
        let segments = if self.jpeg_segments.is_empty() {
            self.build_jpeg_segments()
        } else {
            self.jpeg_segments.clone()
        };
        if segments.is_empty() {
            return Ok(jpeg.to_vec());
        }
        if !jpeg.starts_with(&[0xFF, 0xD8]) {
            return Err("Encoder output is not a JPEG".into());
        }
        let mut at = 2;
        if jpeg.get(2..4) == Some(&[0xFF, 0xE0]) {
            at = 4 + u16::from_be_bytes([jpeg[4], jpeg[5]]) as usize;
        }
        let mut out = Vec::with_capacity(jpeg.len() + segments.iter().map(Vec::len).sum::<usize>());
        out.extend_from_slice(&jpeg[..at]);
        segments.iter().for_each(|s| out.extend_from_slice(s));
        out.extend_from_slice(&jpeg[at..]);
        Ok(out)
    }

    // For a non-JPEG source going to JPEG: rebuild the segments from the decoded blobs
    fn build_jpeg_segments(&self) -> Vec<Vec<u8>> {
        let mut segs = Vec::new();
        if let Some(exif) = &self.exif {
            if EXIF_SIG.len() + exif.len() <= MAX_SEGMENT_PAYLOAD {
                segs.push(segment(APP1, &[EXIF_SIG, exif]));
            }
        }
        if let Some(icc) = &self.icc {
            // Large profiles span several APP2 segments, each tagged with its 1-based index and the count
            let per = MAX_SEGMENT_PAYLOAD - ICC_SIG.len() - 2;
            let count = icc.len().div_ceil(per);
            if (1..=255).contains(&count) {
                for (i, chunk) in icc.chunks(per).enumerate() {
                    segs.push(segment(APP2, &[ICC_SIG, &[(i + 1) as u8, count as u8], chunk]));
                }
            }
        }
        if let Some(xmp) = &self.xmp {
            if XMP_SIG.len() + xmp.len() <= MAX_SEGMENT_PAYLOAD {
                segs.push(segment(APP1, &[XMP_SIG, xmp]));
            }
        }
        segs
    }

    /// Writes iCCP, eXIf and XMP iTXt chunks into an encoded PNG, right after IHDR.
    pub fn embed_in_png(&self, png: &[u8]) -> Result<Vec<u8>, String> {
        const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
        if self.icc.is_none() && self.exif.is_none() && self.xmp.is_none() {
            return Ok(png.to_vec());
        }
        if !png.starts_with(SIG) {
            return Err("Encoder output is not a PNG".into());
        }

        let mut ours = Vec::new();
        if let Some(icc) = &self.icc {
            let mut data = b"ICC Profile\0\0".to_vec(); // name, NUL, compression method 0 (zlib)
            data.extend(miniz_oxide::deflate::compress_to_vec_zlib(icc, 6));
            ours.push(png_chunk(b"iCCP", &data));
        }
        if let Some(exif) = &self.exif {
            ours.push(png_chunk(b"eXIf", exif));
        }
        if let Some(xmp) = &self.xmp {
            // keyword, NUL, uncompressed, method 0, empty language tag, empty translated keyword
            let mut data = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
            data.extend_from_slice(xmp);
            ours.push(png_chunk(b"iTXt", &data));
        }

        let mut out = SIG.to_vec();
        let mut i = SIG.len();
        while i + 12 <= png.len() {
            let len = u32::from_be_bytes(png[i..i + 4].try_into().unwrap()) as usize;
            let end = i + 12 + len;
            if end > png.len() {
                return Err("Encoder output is a truncated PNG".into());
            }
            let kind = &png[i + 4..i + 8];
            let data = &png[i + 8..i + 8 + len];
            // Drop the encoder's own copies of what we're writing; sRGB can't sit beside iCCP
            let replaced = match kind {
                b"iCCP" | b"sRGB" => self.icc.is_some(),
                b"eXIf" => self.exif.is_some(),
                b"iTXt" => self.xmp.is_some() && data.starts_with(b"XML:com.adobe.xmp\0"),
                _ => false,
            };
            if !replaced {
                out.extend_from_slice(&png[i..end]);
            }
            if kind == b"IHDR" {
                ours.iter().for_each(|c| out.extend_from_slice(c));
            }
            i = end;
        }
        Ok(out)
    }

    /// Rewrites a simple WebP as an extended one (VP8X) holding ICCP, EXIF and XMP chunks.
    pub fn embed_in_webp(&self, webp: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        if self.icc.is_none() && self.exif.is_none() && self.xmp.is_none() {
            return Ok(webp.to_vec());
        }
        if webp.len() < 12 || &webp[0..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
            return Err("Encoder output is not a WebP".into());
        }

        let mut image_chunks = Vec::new();
        let mut alpha = false;
        let mut i = 12;
        while i + 8 <= webp.len() {
            let kind: [u8; 4] = webp[i..i + 4].try_into().unwrap();
            let len = u32::from_le_bytes(webp[i + 4..i + 8].try_into().unwrap()) as usize;
            let end = i + 8 + len + (len & 1); // chunks are padded to even sizes
            if i + 8 + len > webp.len() {
                return Err("Encoder output is a truncated WebP".into());
            }
            let data = &webp[i + 8..i + 8 + len];
            match &kind {
                b"VP8X" => alpha |= data.first().is_some_and(|f| f & 0x10 != 0),
                b"ICCP" | b"EXIF" | b"XMP " => {}
                _ => {
                    alpha |= &kind == b"ALPH"
                        // VP8L header: 0x2f, then 14 bits width-1, 14 bits height-1, 1 bit alpha_is_used
                        || (&kind == b"VP8L" && data.len() >= 5
                            && (u32::from_le_bytes(data[1..5].try_into().unwrap()) >> 28) & 1 == 1);
                    image_chunks.push(&webp[i..end.min(webp.len())]);
                }
            }
            i = end;
        }

        let mut flags = 0u8;
        if self.icc.is_some() { flags |= 0x20; }
        if alpha { flags |= 0x10; }
        if self.exif.is_some() { flags |= 0x08; }
        if self.xmp.is_some() { flags |= 0x04; }
        let mut vp8x = vec![flags, 0, 0, 0];
        vp8x.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        vp8x.extend_from_slice(&(height - 1).to_le_bytes()[..3]);

        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &vp8x));
        if let Some(icc) = &self.icc {
            body.extend(riff_chunk(b"ICCP", icc));
        }
        image_chunks.iter().for_each(|c| body.extend_from_slice(c));
        if let Some(exif) = &self.exif {
            body.extend(riff_chunk(b"EXIF", exif));
        }
        if let Some(xmp) = &self.xmp {
            body.extend(riff_chunk(b"XMP ", xmp));
        }

        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        Ok(out)
    }
}

/// The metadata segments of a JPEG's header, in file order: EXIF, XMP and extended XMP
/// (APP1), ICC profile (APP2) and IPTC (APP13). Other APP2 data such as Sony's MPF is left
/// out: its offsets point at preview images the re-encoded file won't have.
pub(crate) fn jpeg_metadata_segments(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if !data.starts_with(&[0xFF, 0xD8]) {
        return out;
    }
    let mut i = 2;
    while i + 4 <= data.len() && data[i] == 0xFF {
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break; // start of scan / end of image: the header is over
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        let end = i + 2 + len;
        if len < 2 || end > data.len() {
            break;
        }
        let payload = &data[i + 4..end];
        let keep = match marker {
            APP1 => [EXIF_SIG, XMP_SIG, XMP_EXT_SIG].iter().any(|s| payload.starts_with(s)),
            APP2 => payload.starts_with(ICC_SIG),
            APP13 => payload.starts_with(IPTC_SIG),
            _ => false,
        };
        if keep {
            out.push(data[i..end].to_vec());
        }
        i = end;
    }
    out
}

fn is_icc_segment(seg: &[u8]) -> bool {
    seg[1] == APP2 && seg[4..].starts_with(ICC_SIG)
}

// ICC header: the data colour space signature lives at bytes 16..20
fn is_rgb_profile(icc: &[u8]) -> bool {
    icc.get(16..20) == Some(b"RGB ")
}

fn segment(marker: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = 2 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut seg = vec![0xFF, marker];
    seg.extend_from_slice(&(len as u16).to_be_bytes());
    parts.iter().for_each(|p| seg.extend_from_slice(p));
    seg
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut c = (data.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(kind);
    c.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    c.extend_from_slice(&hasher.finalize().to_be_bytes());
    c
}

fn riff_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut c = kind.to_vec();
    c.extend_from_slice(&(data.len() as u32).to_le_bytes());
    c.extend_from_slice(data);
    if data.len() % 2 == 1 {
        c.push(0);
    }
    c
}

// XMP may repeat the EXIF orientation as tiff:Orientation="6" or <tiff:Orientation>6</tiff:Orientation>.
// Overwrite the digit in place so the packet's length (and any padding) stays the same.
fn clear_xmp_orientation(xmp: &mut [u8]) {
    const KEY: &[u8] = b"tiff:Orientation";
    let mut i = 0;
    while let Some(pos) = xmp[i..].windows(KEY.len()).position(|w| w == KEY) {
        let at = i + pos + KEY.len();
        let digit = match xmp.get(at..at + 3) {
            Some([b'=', b'"' | b'\'', d, ..]) if d.is_ascii_digit() => Some(at + 2),
            Some([b'>', d, b'<']) if d.is_ascii_digit() => Some(at + 1),
            _ => None,
        };
        if let Some(d) = digit {
            xmp[d] = b'1';
        }
        i = at;
    }
}
