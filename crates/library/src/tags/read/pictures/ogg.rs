use super::*;

pub(super) fn locate(
    input: &mut (impl Read + Seek),
    mut pos: u64,
    end: u64,
    spans: &mut Vec<Span>,
) -> io::Result<()> {
    let mut packet_number = 0;
    let mut fragments: Vec<Span> = Vec::new();
    let mut signature = None;
    let mut header = [0; 27];
    while packet_number < 2 {
        bounded_end(pos, 27, end)?;
        input.seek(SeekFrom::Start(pos))?;
        input.read_exact(&mut header)?;
        if &header[..5] != b"OggS\0" {
            return Err(invalid());
        }
        let count = usize::from(header[26]);
        let mut lacing = [0; 255];
        pos = bounded_end(pos + 27, count as u64, end)?;
        input.read_exact(&mut lacing[..count])?;
        let mut fragment = pos;
        for &size in &lacing[..count] {
            pos = bounded_end(pos, u64::from(size), end)?;
            if size == 255 {
                continue;
            }
            if packet_number == 0 && signature.is_none() && pos - fragment >= 8 {
                input.seek(SeekFrom::Start(fragment))?;
                signature = Some(read::<8>(input)?);
            }
            if packet_number == 1 {
                if fragment < pos {
                    fragments.push(fragment..pos);
                }
                packet_number = 2;
                break;
            }
            packet_number += 1;
            fragment = pos;
        }
        if packet_number == 0 && signature.is_none() && pos - fragment >= 8 {
            input.seek(SeekFrom::Start(fragment))?;
            signature = Some(read::<8>(input)?);
        }
        if packet_number == 1 && fragment < pos {
            fragments.push(fragment..pos);
        }
    }
    let prefix: &[u8] = match signature.as_ref() {
        Some(b"OpusHead") => b"OpusTags",
        Some(bytes) if bytes.starts_with(b"\x01vorbis") => b"\x03vorbis",
        Some(b"Speex   ") => b"",
        _ => return Ok(()),
    };
    let len = fragments.iter().map(|span| span.end - span.start).sum();
    let mut packet = Packet {
        input,
        fragments: &fragments,
        pos: 0,
        len,
    };
    let mut bytes = [0; 8];
    packet.read_exact(&mut bytes[..prefix.len()])?;
    if &bytes[..prefix.len()] != prefix {
        return Err(invalid());
    }
    let mut pictures = Vec::new();
    comments(&mut packet, len, &mut pictures)?;
    let mut start = 0;
    let mut pictures = pictures.into_iter().peekable();
    for fragment in fragments {
        let end = start + fragment.end - fragment.start;
        while let Some(picture) = pictures.peek().filter(|picture| picture.start < end) {
            spans.push(
                fragment.start + picture.start.saturating_sub(start)
                    ..fragment.start + picture.end.min(end) - start,
            );
            if picture.end > end {
                break;
            }
            pictures.next();
        }
        start = end;
    }
    Ok(())
}

/// Seek within the comment packet while leaving page headers and lacing tables out.
struct Packet<'a, R> {
    input: &'a mut R,
    fragments: &'a [Span],
    pos: u64,
    len: u64,
}

impl<R: Read + Seek> Read for Packet<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut offset = self.pos;
        for fragment in self.fragments {
            let size = fragment.end - fragment.start;
            if offset < size {
                self.input.seek(SeekFrom::Start(fragment.start + offset))?;
                let len = (size - offset).min(buf.len() as u64) as usize;
                let read = self.input.read(&mut buf[..len])?;
                self.pos += read as u64;
                return Ok(read);
            }
            offset -= size;
        }
        Ok(0)
    }
}

impl<R> Seek for Packet<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(offset) => self.pos.checked_add_signed(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

impl<R: Read + Seek> InputSeek for Packet<'_, R> {
    fn seek_to(&mut self, pos: u64) -> io::Result<()> {
        self.pos = pos;
        Ok(())
    }
}
