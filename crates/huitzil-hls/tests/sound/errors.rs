// SPDX-License-Identifier: MPL-2.0
use super::*;

fn error(interrupt: bool) -> IoError {
    if interrupt {
        IoError::Interrupted
    } else {
        IoError::UnexpectedEof
    }
}
#[test]
fn sound_request_retries() {
    for fmt in FORMATS {
        let mut v = list(fmt, "video");
        let mut a = list(fmt, "audio");
        v.segments.truncate(6);
        a.segments.truncate(4);
        let play = |hosts: &[Server; 2]| open(&hosts[0], &hosts[1], v.clone(), a.clone(), None);
        let hosts = Default::default();
        let expected = Packets::read(&mut play(&hosts).unwrap());
        for side in 0..2 {
            for n in 1..=hosts[side].0.borrow().requests.len() {
                for interrupt in [true, false] {
                    let servers = [Server::default(), Server::default()];
                    servers[side].0.borrow_mut().fail = Some((n, error(interrupt)));
                    let mut d = match play(&servers) {
                        Ok(d) => d,
                        Err(Error::Io(_)) => play(&servers).unwrap(),
                        Err(e) => panic!("{e}"),
                    };
                    let mut got = Packets::default();
                    loop {
                        match d.read_packet() {
                            Ok(Some(p)) => got.push(&d, p),
                            Err(Error::Io(_)) => continue,
                            Ok(None) => break,
                            Err(e) => panic!("{e}"),
                        }
                    }
                    assert!(servers[side].0.borrow().fail.is_none());
                    got.compare(&expected);
                }
            }
        }
    }
}
#[test]
fn sound_seek_errors() {
    for fmt in FORMATS {
        for side in 0..2 {
            for interrupt in [true, false] {
                let hosts = [Server::default(), Server::default()];
                let mut d = open(
                    &hosts[0],
                    &hosts[1],
                    list(fmt, "video"),
                    list(fmt, "audio"),
                    None,
                )
                .unwrap();
                let mut r = pair(fmt, None);
                for reader in [&mut d, &mut r] {
                    reader.read_packet().unwrap().unwrap();
                }
                let n = hosts[side].0.borrow().requests.len() + 1;
                hosts[side].0.borrow_mut().fail = Some((n, error(interrupt)));
                let target = d.start_us() + 19_000_000;
                assert!(matches!(d.seek(target), Err(Error::Io(_))));
                if side == 1 {
                    r.seek(target).unwrap();
                }
                Packets::read(&mut d).compare(&Packets::read(&mut r));
            }
        }
    }
}
