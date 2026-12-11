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
// ICC payload per APP2 segment, after the signature and the index/count bytes
const ICC_PER_SEGMENT: usize = MAX_SEGMENT_PAYLOAD - ICC_SIG.len() - 2;
// Extended XMP payload per APP1 segment, after the signature, GUID, total length and offset
const XMP_EXT_PER_SEGMENT: usize = MAX_SEGMENT_PAYLOAD - XMP_EXT_SIG.len() - 32 - 8;

#[derive(Default, Clone, Debug)]
pub struct Metadata {
    /// The source's own metadata segments (marker and length included, in file order) when it
    /// is a JPEG. JPEG output uses these verbatim.
    jpeg_segments: Vec<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
    /// TIFF stream, without the "Exif\0\0" prefix
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
    /// Parts the decoder couldn't read ("colour profile", "EXIF", "XMP"). They're skipped
    /// rather than failing the whole file.
    pub unreadable: Vec<&'static str>,
}

impl Metadata {
    /// Reads metadata from `bytes`, the whole source file, using its already-created decoder.
    /// A part that can't be read (a corrupt XMP chunk, say) is left out and noted in
    /// `unreadable`: it shouldn't stop the pixels from being compressed.
    pub fn read(bytes: &[u8], decoder: &mut impl ImageDecoder) -> Metadata {
        let mut unreadable = Vec::new();
        let mut get = |what, r: image::ImageResult<Option<Vec<u8>>>| {
            r.unwrap_or_else(|_| {
                unreadable.push(what);
                None
            })
        };
        let icc = get("colour profile", decoder.icc_profile());
        let exif = get("EXIF", decoder.exif_metadata());
        let xmp = get("XMP", decoder.xmp_metadata());
        let mut meta = Metadata { jpeg_segments: jpeg_metadata_segments(bytes), icc, exif, xmp, unreadable };
        // Pixels always come out as RGB, so a CMYK (or other non-RGB) profile would be wrong
        if meta.icc.as_deref().is_some_and(|icc| !is_rgb_profile(icc)) {
            meta.icc = None;
            meta.jpeg_segments.retain(|s| !is_icc_segment(s));
        }
        meta
    }

    /// Whether `bytes`, the source this was read from, holds anything besides a colour
    /// profile that strip mode would remove. Strip mode must write its output when this is
    /// true, even if the output isn't smaller.
    pub fn has_more_than_colour(&self, bytes: &[u8]) -> bool {
        self.exif.is_some()
            || self.xmp.is_some()
            || self.unreadable.iter().any(|w| *w != "colour profile")
            || has_removable_metadata(bytes)
    }

    /// Only the colour profile: what "strip metadata" keeps, since dropping the profile
    /// changes how the colours look.
    pub fn color_only(self) -> Metadata {
        Metadata {
            jpeg_segments: self.jpeg_segments.into_iter().filter(|s| is_icc_segment(s)).collect(),
            icc: self.icc,
            exif: None,
            xmp: None,
            unreadable: self.unreadable.into_iter().filter(|w| *w == "colour profile").collect(),
        }
    }

    /// Whether JPEG output will hold the EXIF, and with it the orientation tag. When it
    /// won't, the caller must rotate the pixels upright instead.
    pub fn jpeg_carries_exif(&self) -> bool {
        if self.jpeg_segments.is_empty() {
            self.exif.as_ref().is_some_and(|e| EXIF_SIG.len() + e.len() <= MAX_SEGMENT_PAYLOAD)
        } else {
            self.jpeg_segments.iter().any(|s| s[1] == APP1 && s[4..].starts_with(EXIF_SIG))
        }
    }

    /// What `format` output will be missing, as messages for the user.
    pub fn losses(&self, format: &str) -> Vec<String> {
        let is_jpeg = matches!(format, "jpg" | "jpeg");
        let mut out = Vec::new();
        // A JPEG source's segments go to JPEG output verbatim, whatever the decoder made of them
        let verbatim = is_jpeg && !self.jpeg_segments.is_empty();
        if !verbatim && !self.unreadable.is_empty() {
            out.push(format!("Couldn't read the {}, so it wasn't kept", self.unreadable.join(", ")));
        }
        if is_jpeg && self.jpeg_segments.is_empty() {
            if self.exif.is_some() && !self.jpeg_carries_exif() {
                out.push("EXIF too large for JPEG, not kept".into());
            }
            if self.icc.as_ref().is_some_and(|icc| icc_segment_count(icc) > 255) {
                out.push("Colour profile too large for JPEG, not kept".into());
            }
        }
        out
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
            let count = icc_segment_count(icc);
            if (1..=255).contains(&count) {
                for (i, chunk) in icc.chunks(ICC_PER_SEGMENT).enumerate() {
                    segs.push(segment(APP2, &[ICC_SIG, &[(i + 1) as u8, count as u8], chunk]));
                }
            }
        }
        if let Some(xmp) = &self.xmp {
            if XMP_SIG.len() + xmp.len() <= MAX_SEGMENT_PAYLOAD {
                segs.push(segment(APP1, &[XMP_SIG, xmp]));
            } else {
                segs.extend(extended_xmp_segments(xmp));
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
    jpeg_header_segments(data)
        .into_iter()
        .filter(|(marker, seg)| {
            let payload = &seg[4..];
            match *marker {
                APP1 => [EXIF_SIG, XMP_SIG, XMP_EXT_SIG].iter().any(|s| payload.starts_with(s)),
                APP2 => payload.starts_with(ICC_SIG),
                APP13 => payload.starts_with(IPTC_SIG),
                _ => false,
            }
        })
        .map(|(_, seg)| seg.to_vec())
        .collect()
}

// Every segment before the image data, as (marker, whole segment including marker and length)
fn jpeg_header_segments(data: &[u8]) -> Vec<(u8, &[u8])> {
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
        out.push((marker, &data[i..end]));
        i = end;
    }
    out
}

// Anything in the source's container that describes the photo or its owner, beyond a colour
// profile: what strip mode promises to remove. Errs towards yes, since a yes only means the
// stripped file gets written even when it isn't smaller.
fn has_removable_metadata(bytes: &[u8]) -> bool {
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return jpeg_header_segments(bytes).iter().any(|(marker, seg)| match *marker {
            APP2 => !seg[4..].starts_with(ICC_SIG),
            0xEE => !seg[4..].starts_with(b"Adobe"), // APP14 "Adobe" only flags the colour transform
            0xE1..=0xEF | 0xFE => true,               // APP1–APP15 and comments
            _ => false,
        });
    }
    if bytes.starts_with(PNG_SIG) {
        let mut i = PNG_SIG.len();
        while i + 8 <= bytes.len() {
            let len = u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
            if matches!(&bytes[i + 4..i + 8], b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME") {
                return true;
            }
            i = i.saturating_add(12).saturating_add(len);
        }
        return false;
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let mut i = 12;
        while i + 8 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
            if matches!(&bytes[i..i + 4], b"EXIF" | b"XMP ") {
                return true;
            }
            i = i.saturating_add(8).saturating_add(len).saturating_add(len & 1);
        }
    }
    false
}

fn icc_segment_count(icc: &[u8]) -> usize {
    icc.len().div_ceil(ICC_PER_SEGMENT)
}

// XMP too big for one APP1 segment, written the way the XMP spec (part 3) lays it out: a
// small main packet whose xmpNote:HasExtendedXMP names the MD5 of the full packet, which
// follows in extension segments, each carrying that GUID, the full length and its offset.
// Readers merge the two, so the whole original packet survives.
fn extended_xmp_segments(xmp: &[u8]) -> Vec<Vec<u8>> {
    let ext = xmp_without_wrapper(xmp);
    let guid: String = md5(ext).iter().map(|b| format!("{:02X}", b)).collect();
    let main = format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
         <x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
         <rdf:Description rdf:about=\"\" xmlns:xmpNote=\"http://ns.adobe.com/xmp/note/\" xmpNote:HasExtendedXMP=\"{}\"/>\
         </rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>",
        guid
    );
    let total = (ext.len() as u32).to_be_bytes();
    let mut segs = vec![segment(APP1, &[XMP_SIG, main.as_bytes()])];
    for (k, chunk) in ext.chunks(XMP_EXT_PER_SEGMENT).enumerate() {
        let offset = ((k * XMP_EXT_PER_SEGMENT) as u32).to_be_bytes();
        segs.push(segment(APP1, &[XMP_EXT_SIG, guid.as_bytes(), &total, &offset, chunk]));
    }
    segs
}

// The extended part is the x:xmpmeta element without the <?xpacket?> wrapper around it
fn xmp_without_wrapper(xmp: &[u8]) -> &[u8] {
    let find = |needle: &[u8]| xmp.windows(needle.len()).position(|w| w == needle);
    let start = find(b"<x:xmpmeta").or_else(|| find(b"<x:xapmeta"));
    let end = [&b"</x:xmpmeta>"[..], b"</x:xapmeta>"]
        .iter()
        .find_map(|close| xmp.windows(close.len()).rposition(|w| w == *close).map(|p| p + close.len()));
    match (start, end) {
        (Some(s), Some(e)) if s < e => &xmp[s..e],
        _ => xmp,
    }
}

// MD5 (RFC 1321), needed only to name extended XMP
pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());

    let mut h: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    for block in msg.chunks(64) {
        let m: Vec<u32> = block.chunks(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[(i / 16) * 4 + i % 4]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 16];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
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
