// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{Attachment, PacketBuf};
#[derive(Default)]
pub(in crate::subtitles) struct Fonts {
    list: Vec<Attachment>,
    encoded: Vec<Vec<u8>>,
    limit: u64,
}
#[derive(Default)]
pub(super) struct Pending<'a> {
    name: Option<&'a str>,
    pos: u64,
    bytes: Vec<u8>,
    bad: bool,
}
impl<'a> Pending<'a> {
    pub fn line(
        &mut self,
        line: &'a str,
        pos: u64,
        r: &mut Parsed,
        limits: &Limits,
    ) -> Result<(), Error> {
        let (key, name) = field(line);
        if key.eq_ignore_ascii_case("fontname") {
            self.finish(r, limits)?;
            self.name = Some(name.trim());
            self.pos = pos;
        } else if !line.is_empty() {
            if self.name.is_none() {
                return r.diagnostic("SUB-D15", pos);
            }
            if line.len() > 80 || !line.bytes().all(|b| (33..=96).contains(&b)) {
                self.bad = true
            } else {
                self.bytes.try_reserve(line.len()).map_err(oom)?;
                self.bytes.extend_from_slice(line.as_bytes())
            }
        }
        Ok(())
    }
    pub fn finish(&mut self, r: &mut Parsed, limits: &Limits) -> Result<(), Error> {
        let Some(name) = self.name.take() else {
            return Ok(());
        };
        let bytes = std::mem::take(&mut self.bytes);
        if std::mem::take(&mut self.bad)
            || name.is_empty()
            || bytes.is_empty()
            || bytes.len() % 4 == 1
        {
            return r.diagnostic("SUB-D15", self.pos);
        }
        let fonts = &mut r.fonts;
        if fonts.list.len() >= limits.max_mkv_attachments {
            return Err(Error::Limit("ASS attachments".into()));
        }
        let ext = name.rsplit_once('.').map_or("", |x| x.1);
        let mime = if ext.eq_ignore_ascii_case("ttf") {
            "font/ttf"
        } else if ext.eq_ignore_ascii_case("otf") {
            "font/otf"
        } else if ext.eq_ignore_ascii_case("ttc") {
            "font/collection"
        } else {
            "application/octet-stream"
        };
        let mut filename = String::new();
        filename.try_reserve(name.len()).map_err(oom)?;
        filename.push_str(name);
        fonts.list.try_reserve(1).map_err(oom)?;
        fonts.encoded.try_reserve(1).map_err(oom)?;
        fonts.limit = limits.max_mkv_attachment_size;
        fonts.list.push(Attachment {
            name: filename,
            media_type: mime.into(),
            offset: self.pos,
            length: bytes.len() as u64 * 3 / 4,
        });
        fonts.encoded.push(bytes);
        Ok(())
    }
}
impl<S, A: Allocator> AssDemuxer<S, A> {
    pub fn attachments(&self) -> &[Attachment] {
        &self.fonts.list
    }
    pub fn read_attachment(&mut self, index: usize) -> Result<PacketBuf, Error> {
        let a = self
            .fonts
            .list
            .get(index)
            .ok_or_else(|| Error::Data("attachment index".into()))?;
        if a.length > self.fonts.limit {
            return Err(Error::Limit("attachment".into()));
        }
        let mut buf = self
            .alloc
            .alloc(a.length as usize)
            .map_err(|_| Error::Alloc("font".into()))?;
        // SUB-D15. Consume high bits first, discarding padding left in the last sextet.
        let mut bits = 0u16;
        let mut count = 0;
        let mut out = buf.as_mut_slice().iter_mut();
        for b in &self.fonts.encoded[index] {
            bits = (bits << 6) | u16::from(b - 33);
            count += 6;
            if count >= 8 {
                count -= 8;
                if let Some(byte) = out.next() {
                    *byte = (bits >> count) as u8
                }
            }
        }
        Ok(buf)
    }
}
