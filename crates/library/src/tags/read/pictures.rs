//! Locate framed pictures without fetching their contents. The scan presents sparse
//! spans to Lofty, which otherwise reads whole ID3 tags, MP4 ilst atoms and Ogg packets
//! even with read_cover_art(false). Keeping offsets intact preserves audio properties.
//! Whenever tag framing or picture headers look uncertain, locating falls back to a full read.
mod ogg;

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;

type Span = Range<u64>;

pub(super) struct PictureInput<R> {
    source: R,
    source_pos: u64,
    pos: u64,
    spans: Vec<Span>,
    has_picture: bool,
}

impl<R: Read + Seek> PictureInput<R> {
    pub(super) fn new(mut source: R) -> io::Result<Self> {
        let len = source.seek(SeekFrom::End(0))?;
        let mut spans = Vec::new();
        let mut has_picture = false;
        if let Err(err) = locate(&mut source, len, &mut spans, &mut has_picture) {
            // Give Lofty's recovery heuristics the original bytes if we cannot safely
            // establish offsets or verify all tags Lofty will read.
            if !matches!(
                err.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ) {
                return Err(err);
            }
            spans.clear();
            has_picture = false;
        }
        spans.sort_unstable_by_key(|span| (span.start, span.end));
        // Merge overlapping or adjacent spans (e.g. APE tags discovered by both header and footer).
        let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(last) = merged.last_mut()
                && span.start <= last.end
            {
                last.end = last.end.max(span.end);
            } else {
                merged.push(span);
            }
        }
        source.rewind()?;
        Ok(Self {
            source,
            source_pos: 0,
            pos: 0,
            spans: merged,
            has_picture,
        })
    }

    pub(super) fn skipped_bytes(&self) -> u64 {
        self.spans.iter().map(|span| span.end - span.start).sum()
    }

    pub(super) fn has_picture(&self) -> bool {
        self.has_picture
    }
}

impl<R: Read + Seek> Read for PictureInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let next = self.spans.partition_point(|span| span.end <= self.pos);
        let span = self.spans.get(next);
        let read = match span {
            Some(span) if span.start <= self.pos => {
                // Check the cancellable source even for runs of synthetic bytes.
                self.source.stream_position()?;
                let len = (span.end - self.pos).min(buf.len() as u64) as usize;
                buf[..len].fill(0);
                len
            }
            _ => {
                let len = span
                    .map_or(buf.len() as u64, |span| span.start - self.pos)
                    .min(buf.len() as u64) as usize;
                if self.source_pos != self.pos {
                    self.source_pos = self.source.seek(SeekFrom::Start(self.pos))?;
                }
                let read = self.source.read(&mut buf[..len])?;
                self.source_pos += read as u64;
                read
            }
        };
        self.pos += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for PictureInput<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(offset) => self
                .pos
                .checked_add_signed(offset)
                .ok_or(io::ErrorKind::InvalidInput)?,
            SeekFrom::End(_) => {
                self.source_pos = self.source.seek(pos)?;
                self.source_pos
            }
        };
        Ok(self.pos)
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn bounded_end(start: u64, len: u64, limit: u64) -> io::Result<u64> {
    start
        .checked_add(len)
        .filter(|&end| end <= limit)
        .ok_or_else(invalid)
}

trait InputSeek: Read + Seek {
    fn seek_to(&mut self, pos: u64) -> io::Result<()>;
}

impl<R: Read + Seek> InputSeek for BufReader<R> {
    fn seek_to(&mut self, pos: u64) -> io::Result<()> {
        let cur = self.stream_position()?;
        if cur == pos {
            return Ok(());
        }
        if let Ok(delta) = i64::try_from(i128::from(pos) - i128::from(cur)) {
            self.seek_relative(delta)
        } else {
            self.seek(SeekFrom::Start(pos)).map(drop)
        }
    }
}

fn at_raw<const N: usize>(input: &mut (impl Read + Seek), pos: u64) -> io::Result<[u8; N]> {
    input.seek(SeekFrom::Start(pos))?;
    read(input)
}

fn at<const N: usize>(input: &mut (impl InputSeek + ?Sized), pos: u64) -> io::Result<[u8; N]> {
    input.seek_to(pos)?;
    read(input)
}

fn read<const N: usize>(input: &mut (impl Read + ?Sized)) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn locate(
    input: &mut (impl Read + Seek),
    len: u64,
    spans: &mut Vec<Span>,
    has_picture: &mut bool,
) -> io::Result<()> {
    let mut start = 0;
    let mut id3_count = 0usize;
    let before = spans.len();
    // Buffer tag-header and item walks (including 1-byte APE keys and ID3 MIME/descriptions)
    // in a small BufReader, while keeping Ogg page-header hops exact so multi-page pictures
    // are never read across page boundaries.
    if len >= 10 && &at_raw::<3>(input, 0)? == b"ID3" {
        let mut buffered = BufReader::with_capacity(512, &mut *input);
        while len - start >= 10 && &at::<3>(&mut buffered, start)? == b"ID3" {
            start = id3(&mut buffered, start, len, spans)?;
            id3_count += 1;
        }
    }
    if spans.len() > before {
        *has_picture = true;
    }
    if len - start < 4 {
        return if id3_count > 0 && len == start {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let head = at_raw::<4>(input, start)?;
    let before = spans.len();
    match &head {
        b"fLaC" => {
            if id3_count > 1 {
                return Err(invalid());
            }
            let mut buffered = BufReader::with_capacity(512, input);
            flac(&mut buffered, start + 4, len, spans)?;
            *has_picture |= spans.len() > before;
            Ok(())
        }
        b"OggS" if start == 0 => {
            ogg::locate(input, start, len, spans)?;
            *has_picture |= spans.len() > before;
            Ok(())
        }
        b"RIFF" | b"FORM" if start == 0 => {
            let mut buffered = BufReader::with_capacity(512, input);
            iff(&mut buffered, start, len, spans)?;
            *has_picture |= spans.len() > before;
            Ok(())
        }
        _ if start == 0 && len - start >= 8 && &read::<4>(input)? == b"ftyp" => {
            let mut buffered = BufReader::with_capacity(512, input);
            mp4(&mut buffered, start..len, 0, spans)?;
            *has_picture |= spans.len() > before;
            Ok(())
        }
        // Only apply to MPEG/AAC when the audio frame sync immediately follows `start`;
        // leading zero padding, junk (which Lofty searches for ID3v2), or leading APE tags fall back.
        _ if head[0] == 0xff
            && (head[1] & 0xe0) == 0xe0
            && (head[1] & 0x18) != 0x08
            && (head[2] & 0x0c) != 0x0c =>
        {
            let mut buffered = BufReader::with_capacity(512, input);
            ape(&mut buffered, start, len, spans)
        }
        _ => Err(invalid()),
    }
}

fn synchsafe(bytes: [u8; 4]) -> io::Result<u64> {
    if bytes.iter().any(|&byte| byte >= 128) {
        return Err(invalid());
    }
    Ok(bytes
        .into_iter()
        .fold(0, |n, byte| n * 128 + u64::from(byte)))
}

fn id3(
    input: &mut (impl InputSeek + ?Sized),
    start: u64,
    limit: u64,
    spans: &mut Vec<Span>,
) -> io::Result<u64> {
    let header = at::<10>(input, start)?;
    let version = header[3];
    let flags = header[5];
    if &header[..3] != b"ID3" {
        return Err(invalid());
    }
    // Fall back on unsynchronisation (v2.2/v2.3/v2.4), extended headers (including v2.4 update,
    // CRC, or restrictions where Lofty's offset tracking can diverge), v2.2 compression, or unknown flags.
    let valid_flags = match version {
        2 => flags == 0,
        3 => (flags & !0x20) == 0,
        4 => (flags & !(0x20 | 0x10)) == 0,
        _ => false,
    };
    if !valid_flags {
        return Err(invalid());
    }
    let mut pos = start + 10;
    let end = bounded_end(pos, synchsafe(header[6..].try_into().unwrap())?, limit)?;
    let header_size = if version == 2 { 6 } else { 10 };
    while end - pos >= header_size {
        let (id, size, frame_flags) = if version == 2 {
            let bytes = at::<6>(input, pos)?;
            if bytes[0] == 0 {
                break;
            }
            if !bytes[..3]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(invalid());
            }
            let id = [bytes[0], bytes[1], bytes[2], 0];
            let size = u32::from_be_bytes([0, bytes[3], bytes[4], bytes[5]]);
            (id, u64::from(size), 0u16)
        } else {
            let bytes = at::<10>(input, pos)?;
            if bytes[0] == 0 {
                break;
            }
            if version == 3 && bytes[3] == 0 {
                return Err(invalid());
            }
            if !bytes[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(invalid());
            }
            let raw_size = bytes[4..8].try_into().unwrap();
            let size = if version == 3 {
                u64::from(u32::from_be_bytes(raw_size))
            } else {
                synchsafe(raw_size)?
            };
            let flags = u16::from_be_bytes([bytes[8], bytes[9]]);
            (bytes[..4].try_into().unwrap(), size, flags)
        };
        let body = pos + header_size;
        pos = bounded_end(body, size, end)?;
        if matches!(&id, b"APIC" | b"PIC\0") {
            let preservation_mask = if version == 3 { 0xe000 } else { 0x7000 };
            if version >= 3 && (frame_flags & !preservation_mask) != 0 {
                return Err(invalid());
            }
            if size > 0 {
                if version == 2 {
                    validate_pic(input, body, pos)?;
                } else {
                    validate_apic(input, body, pos)?;
                }
                spans.push(body..pos);
            }
        }
    }
    if version == 4 && flags & 0x10 != 0 {
        bounded_end(end, 10, limit)
    } else {
        Ok(end)
    }
}

fn validate_pic(input: &mut (impl InputSeek + ?Sized), body: u64, end: u64) -> io::Result<()> {
    if end - body < 5 {
        return Err(invalid());
    }
    let encoding = at::<1>(input, body)?[0];
    if encoding > 3 {
        return Err(invalid());
    }
    let format = read::<3>(input)?;
    if !matches!(&format, b"PNG" | b"JPG") {
        return Err(invalid());
    }
    let _pic_type = read::<1>(input)?;
    validate_id3_description(input, encoding, body + 5, end)
}

fn validate_apic(input: &mut (impl InputSeek + ?Sized), body: u64, end: u64) -> io::Result<()> {
    if end - body < 2 {
        return Err(invalid());
    }
    let encoding = at::<1>(input, body)?[0];
    if encoding > 3 {
        return Err(invalid());
    }
    // MIME is NUL-terminated Latin-1; cap inspection to a reasonable header length.
    let mut pos = body + 1;
    let mime_limit = end.min(pos + 256);
    let mut terminated = false;
    while pos < mime_limit {
        pos += 1;
        if read::<1>(input)?[0] == 0 {
            terminated = true;
            break;
        }
    }
    if !terminated || pos >= end {
        return Err(invalid());
    }
    let _pic_type = read::<1>(input)?;
    pos += 1;
    validate_id3_description(input, encoding, pos, end)
}

fn validate_id3_description(
    input: &mut (impl Read + ?Sized),
    encoding: u8,
    pos: u64,
    end: u64,
) -> io::Result<()> {
    if encoding == 0 {
        return Ok(());
    }
    let limit = end.min(pos + 512);
    let mut cur = pos;
    let mut raw = Vec::new();
    let mut terminated = false;
    match encoding {
        3 => {
            while cur < limit {
                let b = read::<1>(input)?[0];
                cur += 1;
                if b == 0 {
                    terminated = true;
                    break;
                }
                raw.push(b);
            }
            if !terminated && cur < end {
                return Err(invalid());
            }
            if std::str::from_utf8(&raw).is_err() {
                return Err(invalid());
            }
        }
        1 | 2 => {
            while limit - cur >= 2 {
                let pair = read::<2>(input)?;
                cur += 2;
                if pair == [0, 0] {
                    terminated = true;
                    break;
                }
                raw.extend_from_slice(&pair);
            }
            if !terminated && limit < end {
                return Err(invalid());
            }
            if !raw.is_empty() {
                if encoding == 1 {
                    if raw.len() < 2 {
                        return Err(invalid());
                    }
                    let convert = match [raw[0], raw[1]] {
                        [0xfe, 0xff] => u16::from_be_bytes,
                        [0xff, 0xfe] => u16::from_le_bytes,
                        _ => return Err(invalid()),
                    };
                    let units: Vec<u16> = raw[2..]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| convert(c))
                        .collect();
                    if String::from_utf16(&units).is_err() {
                        return Err(invalid());
                    }
                } else {
                    let units: Vec<u16> = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| u16::from_be_bytes(c))
                        .collect();
                    if String::from_utf16(&units).is_err() {
                        return Err(invalid());
                    }
                }
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

fn valid_fourcc(fourcc: [u8; 4]) -> bool {
    let mut has_spaces = false;
    fourcc.iter().all(|&b| {
        if b == 0x20 {
            has_spaces = true;
        }
        (0x20..=0x7e).contains(&b) && (!has_spaces || b == 0x20)
    })
}

fn iff(
    input: &mut (impl InputSeek + ?Sized),
    start: u64,
    len: u64,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    let header = at::<12>(input, start)?;
    let little = match (&header[..4], &header[8..12]) {
        (b"RIFF", b"WAVE") => true,
        (b"FORM", b"AIFF" | b"AIFC") => false,
        _ => return Err(invalid()),
    };
    let mut pos = start + 12;
    let size = |bytes| {
        if little {
            u64::from(u32::from_le_bytes(bytes))
        } else {
            u64::from(u32::from_be_bytes(bytes))
        }
    };
    let end = bounded_end(start + 8, size(header[4..8].try_into().unwrap()), len)?;
    if end != len {
        return Err(invalid());
    }
    while pos <= end && end - pos >= 8 {
        let chunk = at::<8>(input, pos)?;
        let fourcc: [u8; 4] = chunk[..4].try_into().unwrap();
        if !valid_fourcc(fourcc) {
            return Err(invalid());
        }
        let size = size(chunk[4..].try_into().unwrap());
        let body = pos + 8;
        let next = bounded_end(body, size, end)?;
        if matches!(&fourcc, b"ID3 " | b"id3 ") {
            if size < 10 {
                return Err(invalid());
            }
            id3(input, body, next, spans)?;
        }
        if size % 2 == 1 && next < end {
            if at::<1>(input, next)?[0] != 0 {
                return Err(invalid());
            }
            pos = next + 1;
        } else {
            pos = next;
        }
    }
    Ok(())
}

fn flac(
    input: &mut (impl InputSeek + ?Sized),
    mut pos: u64,
    len: u64,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    let mut seen_comments = false;
    loop {
        let [kind, a, b, c] = at::<4>(input, pos)?;
        let body = pos + 4;
        pos = bounded_end(body, u64::from(u32::from_be_bytes([0, a, b, c])), len)?;
        match kind & 0x7f {
            4 => {
                if seen_comments {
                    return Err(invalid());
                }
                seen_comments = true;
                input.seek_to(body)?;
                comments(input, pos, spans)?;
            }
            6 => {
                if pos - body < 32 {
                    return Err(invalid());
                }
                // type, MIME length/string, description length/string, dimensions,
                // depth and index count, then the length of the actual image.
                let mut field = body + 4;
                for i in 0..2 {
                    bounded_end(field, 4, pos)?;
                    let size = u64::from(u32::from_be_bytes(at(input, field)?));
                    let text_start = field + 4;
                    field = bounded_end(text_start, size, pos)?;
                    if i == 0 && size > 0 {
                        if size > 256 {
                            return Err(invalid());
                        }
                        let mut mime = vec![0; size as usize];
                        input.read_exact(&mut mime)?;
                        if std::str::from_utf8(&mime).is_err() {
                            return Err(invalid());
                        }
                    }
                }
                let image = bounded_end(field, 20, pos)?;
                let size = u64::from(u32::from_be_bytes(at(input, image - 4)?));
                if size == 0 || size > pos - image {
                    return Err(invalid());
                }
                spans.push(image..image + size);
            }
            _ => {}
        }
        if kind & 0x80 != 0 {
            return Ok(());
        }
    }
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_b64_quantum(q: [u8; 4], is_last: bool) -> io::Result<(usize, [u8; 3])> {
    let v0 = b64_val(q[0]).ok_or_else(invalid)?;
    let v1 = b64_val(q[1]).ok_or_else(invalid)?;
    if q[2] == b'=' {
        if !is_last || q[3] != b'=' || (v1 & 0x0f) != 0 {
            return Err(invalid());
        }
        return Ok((1, [(v0 << 2) | (v1 >> 4), 0, 0]));
    }
    let v2 = b64_val(q[2]).ok_or_else(invalid)?;
    if q[3] == b'=' {
        if !is_last || (v2 & 0x03) != 0 {
            return Err(invalid());
        }
        return Ok((2, [(v0 << 2) | (v1 >> 4), (v1 << 4) | (v2 >> 2), 0]));
    }
    let v3 = b64_val(q[3]).ok_or_else(invalid)?;
    Ok((
        3,
        [(v0 << 2) | (v1 >> 4), (v1 << 4) | (v2 >> 2), (v2 << 6) | v3],
    ))
}

fn validate_vorbis_picture(
    input: &mut (impl InputSeek + ?Sized),
    value_start: u64,
    pos: u64,
    is_flac_block: bool,
) -> io::Result<()> {
    let value_len = pos - value_start;
    if value_len == 0 || !value_len.is_multiple_of(4) {
        return Err(invalid());
    }
    if is_flac_block && value_len < 44 {
        return Err(invalid());
    }
    let mut prefix_decoded = Vec::new();
    let total_decoded = if value_len <= 256 {
        input.seek_to(value_start)?;
        let mut buf = vec![0; value_len as usize];
        input.read_exact(&mut buf)?;
        let (chunks, _) = buf.as_chunks::<4>();
        let count = chunks.len();
        for (i, &chunk) in chunks.iter().enumerate() {
            let (n, out) = decode_b64_quantum(chunk, i + 1 == count)?;
            prefix_decoded.extend_from_slice(&out[..n]);
        }
        prefix_decoded.len() as u64
    } else {
        let prefix = at::<48>(input, value_start)?;
        for &chunk in prefix.as_chunks::<4>().0 {
            let (n, out) = decode_b64_quantum(chunk, false)?;
            prefix_decoded.extend_from_slice(&out[..n]);
        }
        let suffix = at::<4>(input, pos - 4)?;
        let (last_n, _) = decode_b64_quantum(suffix, true)?;
        (value_len / 4 - 1) * 3 + last_n as u64
    };
    if is_flac_block {
        if total_decoded < 32 || prefix_decoded.len() < 8 {
            return Err(invalid());
        }
        let mime_len = u32::from_be_bytes(prefix_decoded[4..8].try_into().unwrap()) as u64;
        if mime_len > total_decoded - 32 {
            return Err(invalid());
        }
        if 8 + mime_len <= prefix_decoded.len() as u64
            && std::str::from_utf8(&prefix_decoded[8..8 + mime_len as usize]).is_err()
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn comments(
    input: &mut (impl InputSeek + ?Sized),
    end: u64,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    let header = input.stream_position()?;
    bounded_end(header, 4, end)?;
    let vendor_len = u64::from(u32::from_le_bytes(read(input)?));
    let count_pos = bounded_end(header + 4, vendor_len, end)?;
    bounded_end(count_pos, 4, end)?;
    let count = u32::from_le_bytes(at(input, count_pos)?);
    let mut pos = count_pos + 4;
    for _ in 0..count {
        let body = bounded_end(pos, 4, end)?;
        let size = u64::from(u32::from_le_bytes(at(input, pos)?));
        pos = bounded_end(body, size, end)?;
        // Check the short and long keys separately so the probe never reads into the value.
        let (key_len, is_flac_block) =
            if size >= 9 && read::<9>(input)?.eq_ignore_ascii_case(b"COVERART=") {
                (9, false)
            } else if size >= 23
                && at::<23>(input, body)?.eq_ignore_ascii_case(b"METADATA_BLOCK_PICTURE=")
            {
                (23, true)
            } else {
                continue;
            };
        let value_start = body + key_len;
        validate_vorbis_picture(input, value_start, pos, is_flac_block)?;
        spans.push(value_start..pos);
    }
    Ok(())
}

fn mp4(
    input: &mut (impl InputSeek + ?Sized),
    mut bounds: Span,
    depth: usize,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    while bounds.end - bounds.start >= 8 {
        let atom = at::<8>(input, bounds.start)?;
        let mut body = bounds.start + 8;
        let mut size = u64::from(u32::from_be_bytes(atom[..4].try_into().unwrap()));
        if size == 1 {
            bounded_end(body, 8, bounds.end)?;
            size = u64::from_be_bytes(read(input)?);
            body += 8;
        }
        let end = if size == 0 {
            bounds.end
        } else {
            bounded_end(bounds.start, size, bounds.end)?
        };
        if end < body {
            return Err(invalid());
        }
        match (depth, &atom[4..]) {
            (0, b"moov") | (1, b"udta") | (3, b"ilst") => {
                mp4(input, body..end, depth + 1, spans)?;
            }
            (2, b"meta") if end - body >= 8 => {
                let header = at::<8>(input, body)?;
                // Full meta atoms have four version/flags bytes before their children.
                if !matches!(
                    &header[4..],
                    b"hdlr" | b"ilst" | b"mhdr" | b"ctry" | b"lang"
                ) {
                    body += 4;
                }
                mp4(input, body..end, depth + 1, spans)?;
            }
            (4, b"covr") => {
                mp4_covr(input, body..end, spans)?;
            }
            _ => {}
        }
        bounds.start = end;
    }
    Ok(())
}

fn mp4_covr(
    input: &mut (impl InputSeek + ?Sized),
    mut bounds: Span,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    while bounds.end - bounds.start >= 8 {
        let atom = at::<8>(input, bounds.start)?;
        let body = bounds.start + 8;
        let size = u64::from(u32::from_be_bytes(atom[..4].try_into().unwrap()));
        // Any non-data child, extended size, empty payload, or unsupported type causes Lofty to
        // discard or diverge on the covr atom; fall back to full read.
        if &atom[4..] != b"data" || size < 17 {
            return Err(invalid());
        }
        let end = bounded_end(bounds.start, size, bounds.end)?;
        let type_and_flags = at::<4>(input, body)?;
        let type_set = type_and_flags[0];
        let kind = u32::from_be_bytes([0, type_and_flags[1], type_and_flags[2], type_and_flags[3]]);
        if type_set != 0 || !matches!(kind, 0 | 12 | 13 | 14 | 27) {
            return Err(invalid());
        }
        spans.push(body + 8..end);
        bounds.start = end;
    }
    if bounds.start != bounds.end {
        return Err(invalid());
    }
    Ok(())
}

fn ape(
    input: &mut (impl InputSeek + ?Sized),
    start: u64,
    mut end: u64,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    if end - start >= 32 && &at::<8>(input, start)? == b"APETAGEX" {
        let header = at::<20>(input, start)?;
        let size = u64::from(u32::from_le_bytes(header[12..16].try_into().unwrap()));
        let count = u32::from_le_bytes(header[16..].try_into().unwrap());
        ape_items(
            input,
            start + 32,
            bounded_end(start + 32, size, end)?,
            count,
            spans,
        )?;
    }
    if !ape_footer(input, start, end, spans)?
        && end - start >= 128
        && &at::<3>(input, end - 128)? == b"TAG"
    {
        end -= 128;
        ape_footer(input, start, end, spans)?;
    }
    Ok(())
}

fn ape_footer(
    input: &mut (impl InputSeek + ?Sized),
    start: u64,
    mut end: u64,
    spans: &mut Vec<Span>,
) -> io::Result<bool> {
    if end - start >= 15 {
        let footer = at::<15>(input, end - 15)?;
        if &footer[6..] == b"LYRICS200" {
            let size = std::str::from_utf8(&footer[..6])
                .ok()
                .and_then(|size| size.parse::<u64>().ok())
                .ok_or_else(invalid)?;
            end = end
                .checked_sub(size + 15)
                .filter(|&pos| pos >= start)
                .ok_or_else(invalid)?;
        }
    }
    if end - start < 32 {
        return Ok(false);
    }
    let footer = at::<20>(input, end - 32)?;
    if &footer[..8] != b"APETAGEX" {
        return Ok(false);
    }
    let size = u64::from(u32::from_le_bytes(footer[12..16].try_into().unwrap()));
    let count = u32::from_le_bytes(footer[16..].try_into().unwrap());
    let items = end
        .checked_sub(size)
        .filter(|&pos| pos >= start)
        .ok_or_else(invalid)?;
    ape_items(input, items, end - 32, count, spans)?;
    Ok(true)
}

fn ape_items(
    input: &mut (impl InputSeek + ?Sized),
    mut pos: u64,
    end: u64,
    count: u32,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    for _ in 0..count {
        bounded_end(pos, 8, end)?;
        let size = u64::from(u32::from_le_bytes(at(input, pos)?));
        let flags = u32::from_le_bytes(read(input)?);
        pos += 8;
        let mut key = Vec::new();
        loop {
            pos = bounded_end(pos, 1, end)?;
            let [byte] = read(input)?;
            if byte == 0 {
                break;
            }
            if key.len() == 255 {
                return Err(invalid());
            }
            key.push(byte);
        }
        let value = pos;
        pos = bounded_end(value, size, end)?;
        if size > 0
            && (flags >> 1) & 3 == 1
            && std::str::from_utf8(&key)
                .is_ok_and(|key| lofty::ape::APE_PICTURE_TYPES.contains(&key))
        {
            spans.push(value..pos);
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "desktop-fs"))]
mod tests;
