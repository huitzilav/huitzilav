// SPDX-License-Identifier: MPL-2.0
//! CAPI-D41. A versioned list, independent of pointer size and native time formats.
use super::Status;
use huitzil_transport_http::Http3Server;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PREFIX: &[u8; 5] = b"HZ3S\x01";
const LIMIT: usize = 64;

fn checksum(data: &[u8]) -> [u8; 8] {
    data.iter()
        .fold(0xcbf29ce484222325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        })
        .to_le_bytes()
}

fn millis(d: Duration) -> Result<u64, Status> {
    d.as_millis().try_into().map_err(|_| Status::Data)
}
fn date(t: SystemTime) -> Result<u64, Status> {
    millis(t.duration_since(UNIX_EPOCH).map_err(|_| Status::Data)?)
}
fn valid_host(host: &[u8]) -> bool {
    !host.is_empty() && host.len() <= 255 && host.iter().all(u8::is_ascii_graphic)
}

pub(super) fn encode(servers: &[Http3Server]) -> Result<Vec<u8>, Status> {
    if servers.len() > LIMIT {
        return Err(Status::Data);
    }
    let mut out = PREFIX.to_vec();
    out.push(servers.len() as u8);
    for s in servers {
        if !valid_host(s.host.as_bytes()) {
            return Err(Status::Data);
        }
        out.push(s.host.len() as u8);
        out.extend_from_slice(s.host.as_bytes());
        out.extend(s.port.to_le_bytes());
        out.extend(s.http3_port.to_le_bytes());
        out.extend(date(s.until)?.to_le_bytes());
        out.push(s.persist.into());
        out.extend(millis(s.handshake)?.to_le_bytes());
        out.push(s.tcp_speed.is_some().into());
        if let Some(speed) = s.tcp_speed {
            out.extend(speed.to_le_bytes())
        }
        out.push(s.slower_films);
        out.push(s.rests_until.is_some().into());
        if let Some(t) = s.rests_until {
            out.extend(date(t)?.to_le_bytes())
        }
    }
    out.extend(checksum(&out));
    Ok(out)
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Status> {
        let (bytes, rest) = self.0.split_first_chunk().ok_or(Status::Data)?;
        self.0 = rest;
        Ok(*bytes)
    }
    fn byte(&mut self) -> Result<u8, Status> {
        Ok(self.take::<1>()?[0])
    }
    fn flag(&mut self) -> Result<bool, Status> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Status::Data),
        }
    }
    fn duration(&mut self) -> Result<Duration, Status> {
        Ok(Duration::from_millis(u64::from_le_bytes(self.take()?)))
    }
    fn date(&mut self) -> Result<SystemTime, Status> {
        UNIX_EPOCH.checked_add(self.duration()?).ok_or(Status::Data)
    }
}

// Walk once without allocating. Only the second pass copies the names.
fn records(data: &[u8], mut append: impl FnMut(&str, Http3Server)) -> Result<(), Status> {
    let mut r = Reader(data.strip_prefix(PREFIX).ok_or(Status::Data)?);
    let count = r.byte()? as usize;
    if count > LIMIT {
        return Err(Status::Data);
    }
    for _ in 0..count {
        let len = r.byte()? as usize;
        let (name, rest) = r.0.split_at_checked(len).ok_or(Status::Data)?;
        if !valid_host(name) {
            return Err(Status::Data);
        }
        r.0 = rest;
        let server = Http3Server {
            host: String::new(),
            port: u16::from_le_bytes(r.take()?),
            http3_port: u16::from_le_bytes(r.take()?),
            until: r.date()?,
            persist: r.flag()?,
            handshake: r.duration()?,
            tcp_speed: if r.flag()? {
                Some(u64::from_le_bytes(r.take()?))
            } else {
                None
            },
            slower_films: r.byte()?,
            rests_until: if r.flag()? { Some(r.date()?) } else { None },
        };
        append(std::str::from_utf8(name).map_err(|_| Status::Data)?, server);
    }
    if !r.0.is_empty() {
        return Err(Status::Data);
    }
    Ok(())
}

pub(super) fn decode(data: &[u8]) -> Result<Vec<Http3Server>, Status> {
    let (body, sum) = data.split_last_chunk::<8>().ok_or(Status::Data)?;
    records(body, |_, _| {})?;
    if checksum(body) != *sum {
        return Err(Status::Data);
    }
    let mut servers = Vec::new();
    records(body, |name, mut server| {
        server.host = name.to_owned();
        servers.push(server);
    })?;
    Ok(servers)
}

#[cfg(feature = "fuzzing")]
pub fn exercise_client_saved(input: &[u8]) {
    if let Ok(servers) = decode(input) {
        let bytes = encode(&servers).expect("validated list");
        assert_eq!(decode(&bytes).expect("encoded list"), servers);
    }
}

#[cfg(test)]
mod tests;
