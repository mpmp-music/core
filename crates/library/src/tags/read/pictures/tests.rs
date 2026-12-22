use std::fs;
use std::io::Cursor;
use std::path::Path;

use lofty::ape::{ApeItem, ApeTag};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::{Accessor, ItemValue, Tag, TagExt, TagType};

use super::*;
use crate::tags::read::{TagError, TrackMeta, read_scan_track, read_track};

struct Guarded {
    label: String,
    contents: Cursor<Vec<u8>>,
    forbidden: Vec<Span>,
    forbidden_bytes_read: u64,
    reads: Vec<Span>,
}

impl Guarded {
    fn new(label: String, bytes: Vec<u8>, forbidden: Vec<Span>) -> Self {
        Self {
            label,
            contents: Cursor::new(bytes),
            forbidden,
            forbidden_bytes_read: 0,
            reads: Vec::new(),
        }
    }
}

impl Read for Guarded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.contents.position();
        let n = self.contents.read(buf)?;
        let end = start + n as u64;
        for span in &self.forbidden {
            let overlap_start = start.max(span.start);
            let overlap_end = end.min(span.end);
            if overlap_end > overlap_start {
                self.forbidden_bytes_read += overlap_end - overlap_start;
                self.reads.push(start..end);
                assert!(
                    self.forbidden_bytes_read <= 1024,
                    "{}: physical read {start}..{end} exceeded locator lookahead budget ({} bytes in forbidden spans, reads: {:?})",
                    self.label,
                    self.forbidden_bytes_read,
                    self.reads,
                );
            }
        }
        Ok(n)
    }
}

impl Seek for Guarded {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.contents.seek(pos)
    }
}

fn read_both_bytes(
    bytes: &[u8],
) -> (
    Result<TrackMeta, TagError>,
    Result<TrackMeta, TagError>,
    u64,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.bin");
    fs::write(&path, bytes).unwrap();
    let expected = read_track(&path, None);
    let mut skipped = 0;
    let scan = read_scan_track(Cursor::new(bytes), None, &mut skipped, true);
    (expected, scan, skipped)
}

fn assert_scan_matches_full(bytes: &[u8]) {
    let (expected, scan, _) = read_both_bytes(bytes);
    match (expected, scan) {
        (Ok(expected), Ok(scan)) => assert_eq!(scan, expected),
        (Err(expected), Err(scan)) => assert_eq!(
            std::mem::discriminant(&scan),
            std::mem::discriminant(&expected),
            "scan error {scan:?} != expected error {expected:?}"
        ),
        (expected, scan) => panic!("mismatch: expected {expected:?}, scan {scan:?}"),
    }
}

fn synchsafe_u32(val: u32) -> [u8; 4] {
    [
        ((val >> 21) & 0x7f) as u8,
        ((val >> 14) & 0x7f) as u8,
        ((val >> 7) & 0x7f) as u8,
        (val & 0x7f) as u8,
    ]
}

fn id3_tag(version: u8, tag_flags: u8, frames: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + frames.len());
    out.extend_from_slice(b"ID3");
    out.push(version);
    out.push(0);
    out.push(tag_flags);
    out.extend_from_slice(&synchsafe_u32(frames.len() as u32));
    out.extend_from_slice(frames);
    out
}

fn id3_frame_v23_v24(version: u8, id: &[u8; 4], flags: u16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + body.len());
    out.extend_from_slice(id);
    if version == 4 {
        out.extend_from_slice(&synchsafe_u32(body.len() as u32));
    } else {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn id3_apic_body(encoding: u8, mime: &[u8], pic_type: u8, desc: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(encoding);
    out.extend_from_slice(mime);
    out.push(0);
    out.push(pic_type);
    out.extend_from_slice(desc);
    out.extend_from_slice(data);
    out
}

fn id3_v22_pic_frame(encoding: u8, format: &[u8; 3], pic_type: u8, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(encoding);
    body.extend_from_slice(format);
    body.push(pic_type);
    body.push(0);
    body.extend_from_slice(data);
    let len = body.len() as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"PIC");
    out.extend_from_slice(&len.to_be_bytes()[1..4]);
    out.extend_from_slice(&body);
    out
}

fn minimal_bmp() -> Vec<u8> {
    let mut image = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 4, image::Rgb([0xab; 3])))
        .write_to(&mut image, image::ImageFormat::Bmp)
        .unwrap();
    image.into_inner()
}

fn minimal_aiff() -> Vec<u8> {
    let frames = 100u32;
    let mut comm = Vec::new();
    comm.extend(1u16.to_be_bytes());
    comm.extend(frames.to_be_bytes());
    comm.extend(16u16.to_be_bytes());
    comm.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]);
    let ssnd = vec![0u8; 8 + frames as usize * 2];
    let mut body = b"AIFF".to_vec();
    for (id, data) in [(b"COMM", comm), (b"SSND", ssnd)] {
        body.extend(id);
        body.extend((data.len() as u32).to_be_bytes());
        body.extend(data);
    }
    let mut out = b"FORM".to_vec();
    out.extend((body.len() as u32).to_be_bytes());
    out.extend(body);
    out
}

fn mp3_audio_bytes() -> Vec<u8> {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.mp3");
    let raw = fs::read(source).unwrap();
    // Strip any existing leading ID3v2 tag if present so tests control tag framing precisely.
    if raw.starts_with(b"ID3") && raw.len() >= 10 {
        let size = synchsafe(raw[6..10].try_into().unwrap()).unwrap() as usize;
        raw[10 + size..].to_vec()
    } else {
        raw
    }
}

fn mp4_atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn mp4_data_atom(type_set: u8, kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + payload.len());
    body.push(type_set);
    body.extend_from_slice(&kind.to_be_bytes()[1..4]);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(payload);
    mp4_atom(b"data", &body)
}

#[test]
fn scan_keeps_metadata_and_avoids_physical_image_reads_in_each_container() {
    let dir = tempfile::tempdir().unwrap();
    let mut image = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(256, 256, image::Rgb([0xab; 3])))
        .write_to(&mut image, image::ImageFormat::Bmp)
        .unwrap();
    let image = image.into_inner();
    for (extension, ape_tag) in [
        ("flac", false),
        ("mp3", false),
        ("wav", false),
        ("m4a", false),
        ("ogg", false),
        ("opus", false),
        ("mp3", true),
    ] {
        let name = format!("sine44_a.{extension}");
        let path = dir.path().join(&name);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures");
        fs::copy(source.join(name), &path).unwrap();
        let picture = Picture::unchecked(image.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Bmp)
            .build();
        if ape_tag {
            let mut tag = ApeTag::new();
            tag.insert(
                ApeItem::new(
                    picture.pic_type().as_ape_key().unwrap().to_owned(),
                    ItemValue::Binary(picture.as_ape_bytes()),
                )
                .unwrap(),
            );
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
        } else {
            let mut tagged = lofty::read_from_path(&path).unwrap();
            if tagged.primary_tag().is_none() {
                tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
            }
            let tag = tagged.primary_tag_mut().unwrap();
            tag.set_title("Tagged title".into());
            tag.push_picture(picture);
            tagged.save_to_path(&path, WriteOptions::default()).unwrap();
        }

        let bytes = fs::read(&path).unwrap();
        let expected = read_track(&path, None).unwrap();
        assert_eq!(
            expected.has_embedded_art, !ape_tag,
            "{extension}, APE {ape_tag}"
        );
        let forbidden = if ["ogg", "opus"].contains(&extension) {
            // Locate the base64 encoding of the repeated 0xab in the image. Runs
            // are interrupted by Ogg page headers.
            let markers: [&[u8]; 3] = [
                b"q6urq6urq6urq6ur",
                b"urq6urq6urq6urq6",
                b"rq6urq6urq6urq6u",
            ];
            let mut spans: Vec<Span> = Vec::new();
            for (start, window) in bytes.windows(16).enumerate() {
                if markers.contains(&window) {
                    let start = start as u64;
                    if let Some(last) = spans.last_mut().filter(|last| start <= last.end) {
                        last.end = start + 16;
                    } else {
                        spans.push(start..start + 16);
                    }
                }
            }
            assert!(spans.len() > 1);
            spans
        } else {
            let start = bytes
                .windows(54)
                .position(|window| window == &image[..54])
                .unwrap() as u64;
            std::iter::once(start..start + image.len() as u64).collect()
        };
        let mut skipped = 0;
        let scan = read_scan_track(
            Guarded::new(format!("{extension}, APE {ape_tag}"), bytes, forbidden),
            None,
            &mut skipped,
            true,
        )
        .unwrap_or_else(|err| panic!("{extension}, APE {ape_tag}: {err}"));
        assert!(skipped >= image.len() as u64, "{extension}, APE {ape_tag}");
        assert_eq!(scan, expected, "{extension}, APE {ape_tag}");
        if ape_tag {
            assert_eq!(
                crate::cover::read_cover(&path).unwrap(),
                None,
                "{extension}, APE {ape_tag}",
            );
        } else {
            assert_eq!(
                crate::cover::read_cover(&path).unwrap().unwrap().data,
                image,
                "{extension}, APE {ape_tag}",
            );
        }
    }
}

#[test]
fn id3_malformed_apic_pic_and_flags_fall_back_to_full_read_errors() {
    let mp3 = mp3_audio_bytes();
    let img = minimal_bmp();

    // APIC with invalid encoding byte 7 -> must fail just like read_track.
    let bad_enc = id3_frame_v23_v24(
        3,
        b"APIC",
        0,
        &id3_apic_body(7, b"image/bmp", 3, &[0], &img),
    );
    let mut bytes = id3_tag(3, 0, &bad_enc);
    bytes.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&bytes);
    assert!(expected.is_err());
    assert!(scan.is_err());
    assert_eq!(skipped, 0);

    // ID3v2.2 PIC with unsupported format "BMP" -> must fail like read_track.
    let bad_pic = id3_v22_pic_frame(0, b"BMP", 3, &img);
    let mut bytes = id3_tag(2, 0, &bad_pic);
    bytes.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&bytes);
    assert!(expected.is_err());
    assert!(scan.is_err());
    assert_eq!(skipped, 0);

    // Compressed APIC without compression feature (v2.3 flag 0x0080) -> must fail like read_track.
    let compressed = id3_frame_v23_v24(
        3,
        b"APIC",
        0x0080,
        &[
            0, 0, 0, 16, 0, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g', 0, 3, 0,
        ],
    );
    let mut bytes = id3_tag(3, 0, &compressed);
    bytes.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&bytes);
    assert!(expected.is_err());
    assert!(scan.is_err());
    assert_eq!(skipped, 0);

    // Encrypted APIC without data-length indicator (v2.4 flag 0x0004) -> must fail like read_track.
    let encrypted = id3_frame_v23_v24(
        4,
        b"APIC",
        0x0004,
        &[
            0x80, 0, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g', 0, 3, 0,
        ],
    );
    let mut bytes = id3_tag(4, 0, &encrypted);
    bytes.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&bytes);
    assert!(expected.is_err());
    assert!(scan.is_err());
    assert_eq!(skipped, 0);
}

#[test]
fn id3_variants_extended_update_unsync_and_leading_junk_match_full_read() {
    let mp3 = mp3_audio_bytes();
    let img = minimal_bmp();

    // ID3v2.2 valid PIC ("PNG" / "JPG").
    let pic = id3_v22_pic_frame(0, b"PNG", 3, &img);
    let mut v22 = id3_tag(2, 0, &pic);
    v22.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&v22);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert_eq!(scan.unwrap(), expected.unwrap());
    assert!(skipped >= img.len() as u64);

    // ID3v2.4 valid APIC + UTF-8 description.
    let apic24 = id3_frame_v23_v24(
        4,
        b"APIC",
        0,
        &id3_apic_body(3, b"image/bmp", 3, b"front\0", &img),
    );
    let mut v24 = id3_tag(4, 0, &apic24);
    v24.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&v24);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert_eq!(scan.unwrap(), expected.unwrap());
    assert!(skipped >= img.len() as u64);

    // ID3v2.4 extended header with "update" flag (0x40) -> uncertain, must fall back and match.
    let mut ext_tag_body = Vec::new();
    ext_tag_body.extend_from_slice(&synchsafe_u32(7)); // ext header size = 7
    ext_tag_body.push(1); // flag bytes
    ext_tag_body.push(0x40); // Tag is an update
    ext_tag_body.push(0); // update flag data length = 0
    ext_tag_body.extend_from_slice(&apic24);
    let mut v24_ext = id3_tag(4, 0x40, &ext_tag_body);
    v24_ext.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&v24_ext);
    assert_eq!(skipped, 0);
    assert_eq!(scan.unwrap(), expected.unwrap());

    // ID3v2.3 tag-wide unsynchronisation (flags = 0x80) -> must fall back and match.
    let unsync_apic = id3_frame_v23_v24(
        3,
        b"APIC",
        0,
        &id3_apic_body(0, b"image/bmp", 3, &[0], &img),
    );
    let mut v23_unsync = id3_tag(3, 0x80, &unsync_apic);
    v23_unsync.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&v23_unsync);
    assert_eq!(skipped, 0);
    assert_eq!(scan.unwrap(), expected.unwrap());

    // MP3 with leading zero padding + junk before ID3v2 -> must fall back and still detect embedded art.
    let mut padded = vec![0u8; 32];
    padded.extend_from_slice(b"JUNK");
    padded.extend_from_slice(&id3_tag(
        3,
        0,
        &id3_frame_v23_v24(
            3,
            b"APIC",
            0,
            &id3_apic_body(0, b"image/bmp", 3, &[0], &img),
        ),
    ));
    padded.extend_from_slice(&mp3);
    let (expected, scan, skipped) = read_both_bytes(&padded);
    assert_eq!(skipped, 0);
    let expected = expected.unwrap();
    assert!(expected.has_embedded_art);
    assert_eq!(scan.unwrap(), expected);
}

#[test]
fn vorbis_invalid_base64_and_mp4_mixed_covr_fall_back_and_match_full_read() {
    let dir = tempfile::tempdir().unwrap();
    let img = minimal_bmp();

    // Ogg Vorbis with invalid base64 METADATA_BLOCK_PICTURE and COVERART.
    let ogg_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.ogg");
    for (key, value) in [
        ("METADATA_BLOCK_PICTURE", "not-valid-base64!!!"),
        ("COVERART", "%%%"),
    ] {
        let path = dir.path().join(format!("bad_{key}.ogg"));
        fs::copy(&ogg_src, &path).unwrap();
        let mut comments = lofty::ogg::tag::VorbisComments::new();
        comments.push(key.into(), value.into());
        comments
            .save_to_path(&path, WriteOptions::default())
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let (expected, scan, skipped) = read_both_bytes(&bytes);
        let expected = expected.unwrap();
        assert!(!expected.has_embedded_art, "{key}");
        assert_eq!(skipped, 0, "{key}");
        assert_eq!(scan.unwrap(), expected, "{key}");
    }

    // MP4 with multiple covr data atoms (valid + valid, and valid + invalid data type).
    let m4a_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.m4a");
    let base_m4a = fs::read(m4a_src).unwrap();
    // Build a clean m4a with two valid covr data atoms via lofty, then splice/append an invalid one.
    let valid_multi_path = dir.path().join("multi.m4a");
    fs::write(&valid_multi_path, &base_m4a).unwrap();
    let mut tagged = lofty::read_from_path(&valid_multi_path).unwrap();
    let tag = tagged.primary_tag_mut().unwrap();
    tag.push_picture(
        Picture::unchecked(img.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Bmp)
            .build(),
    );
    tag.push_picture(
        Picture::unchecked(img.clone())
            .pic_type(PictureType::CoverBack)
            .mime_type(MimeType::Bmp)
            .build(),
    );
    tagged
        .save_to_path(&valid_multi_path, WriteOptions::default())
        .unwrap();
    let multi_bytes = fs::read(&valid_multi_path).unwrap();
    let (expected, scan, skipped) = read_both_bytes(&multi_bytes);
    let expected = expected.unwrap();
    assert!(expected.has_embedded_art);
    assert!(skipped >= (img.len() * 2) as u64);
    assert_eq!(scan.unwrap(), expected);

    // Build an m4a where `covr` mixes a valid BMP data atom (kind=27) with an unknown data atom (kind=99).
    let mixed_covr = mp4_atom(
        b"covr",
        &[mp4_data_atom(0, 27, &img), mp4_data_atom(0, 99, b"bad")].concat(),
    );
    let ilst = mp4_atom(b"ilst", &mixed_covr);
    let mut meta_payload = vec![0u8; 4];
    meta_payload.extend_from_slice(&mp4_atom(b"hdlr", &[0u8; 25]));
    meta_payload.extend_from_slice(&ilst);
    let udta = mp4_atom(b"udta", &mp4_atom(b"meta", &meta_payload));
    // Replace or inject into a copy of `tone-faststart.m4a` without existing udta, or splice into moov.
    let tone_m4a =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tag_edit/data/tone-faststart.m4a");
    let mut raw_tone = fs::read(tone_m4a).unwrap();
    // Locate `moov` at top level and append `udta` inside `moov` (updating moov size).
    let mut off = 0usize;
    let mut moov_pos = None;
    while off + 8 <= raw_tone.len() {
        let size = u32::from_be_bytes(raw_tone[off..off + 4].try_into().unwrap()) as usize;
        if &raw_tone[off + 4..off + 8] == b"moov" {
            moov_pos = Some((off, size));
            break;
        }
        off += size;
    }
    let (moov_start, moov_size) = moov_pos.unwrap();
    let moov_end = moov_start + moov_size;
    let new_moov_size = (moov_size + udta.len()) as u32;
    raw_tone[moov_start..moov_start + 4].copy_from_slice(&new_moov_size.to_be_bytes());
    raw_tone.splice(moov_end..moov_end, udta);
    let (expected, scan, skipped) = read_both_bytes(&raw_tone);
    let expected = expected.unwrap();
    assert!(!expected.has_embedded_art);
    assert_eq!(skipped, 0);
    assert_eq!(scan.unwrap(), expected);
}

#[test]
fn fallback_containers_and_edge_cases_match_full_read() {
    let dir = tempfile::tempdir().unwrap();
    let img = minimal_bmp();

    // 1. Multiple pictures in ID3v2 and FLAC.
    let mp3_path = dir.path().join("multi.mp3");
    fs::write(&mp3_path, mp3_audio_bytes()).unwrap();
    let mut tagged = lofty::read_from_path(&mp3_path).unwrap();
    tagged.insert_tag(Tag::new(TagType::Id3v2));
    for pic_type in [PictureType::CoverFront, PictureType::CoverBack] {
        tagged.primary_tag_mut().unwrap().push_picture(
            Picture::unchecked(img.clone())
                .pic_type(pic_type)
                .mime_type(MimeType::Bmp)
                .build(),
        );
    }
    tagged
        .save_to_path(&mp3_path, WriteOptions::default())
        .unwrap();
    let mp3_bytes = fs::read(&mp3_path).unwrap();
    let (expected, scan, skipped) = read_both_bytes(&mp3_bytes);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert!(skipped >= (img.len() * 2) as u64);
    assert_eq!(scan.unwrap(), expected.unwrap());

    let flac_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.flac");
    let flac_path = dir.path().join("multi.flac");
    fs::copy(&flac_src, &flac_path).unwrap();
    let mut tagged = lofty::read_from_path(&flac_path).unwrap();
    for pic_type in [PictureType::CoverFront, PictureType::CoverBack] {
        tagged.primary_tag_mut().unwrap().push_picture(
            Picture::unchecked(img.clone())
                .pic_type(pic_type)
                .mime_type(MimeType::Bmp)
                .build(),
        );
    }
    tagged
        .save_to_path(&flac_path, WriteOptions::default())
        .unwrap();
    let flac_bytes = fs::read(&flac_path).unwrap();
    let (expected, scan, skipped) = read_both_bytes(&flac_bytes);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert!(skipped >= (img.len() * 2) as u64);
    assert_eq!(scan.unwrap(), expected.unwrap());

    // 2. FLAC with an ID3v2 prefix.
    let prefix = id3_tag(
        3,
        0,
        &id3_frame_v23_v24(
            3,
            b"APIC",
            0,
            &id3_apic_body(0, b"image/bmp", 3, &[0], &img),
        ),
    );
    let mut flac_with_id3 = prefix;
    flac_with_id3.extend_from_slice(&fs::read(&flac_src).unwrap());
    let (expected, scan, skipped) = read_both_bytes(&flac_with_id3);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert!(skipped >= img.len() as u64);
    assert_eq!(scan.unwrap(), expected.unwrap());

    // 3. AIFF with ID3 chunk containing APIC.
    let aiff_path = dir.path().join("art.aiff");
    fs::write(&aiff_path, minimal_aiff()).unwrap();
    let mut tagged = lofty::read_from_path(&aiff_path).unwrap();
    tagged.insert_tag(Tag::new(TagType::Id3v2));
    let tag = tagged.primary_tag_mut().unwrap();
    tag.set_title("AIFF Track".into());
    tag.push_picture(
        Picture::unchecked(img.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Bmp)
            .build(),
    );
    tagged
        .save_to_path(&aiff_path, WriteOptions::default())
        .unwrap();
    let aiff_bytes = fs::read(&aiff_path).unwrap();
    let (expected, scan, skipped) = read_both_bytes(&aiff_bytes);
    assert!(expected.as_ref().unwrap().has_embedded_art);
    assert!(skipped >= img.len() as u64);
    assert_eq!(scan.unwrap(), expected.unwrap());

    // 4. Truncated file.
    let truncated = &flac_bytes[..flac_bytes.len() / 2];
    assert_scan_matches_full(truncated);
}
