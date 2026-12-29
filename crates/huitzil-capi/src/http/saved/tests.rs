// SPDX-License-Identifier: MPL-2.0
use super::*;

fn pair() -> Vec<Http3Server> {
    let until = UNIX_EPOCH + Duration::from_millis(2_000_000_000_001);
    let first = Http3Server {
        host: "a".into(),
        port: 443,
        http3_port: 8443,
        until,
        persist: true,
        handshake: Duration::from_millis(123),
        tcp_speed: Some(0),
        slower_films: 1,
        rests_until: Some(until - Duration::from_secs(10)),
    };
    let second = Http3Server {
        host: std::net::Ipv6Addr::LOCALHOST.to_string(),
        persist: false,
        tcp_speed: None,
        rests_until: None,
        ..first.clone()
    };
    vec![first, second]
}

#[test]
fn round_trip() {
    let mut full = pair();
    full.resize(LIMIT, full[0].clone());
    full[63].host = "a".repeat(255);
    for servers in [vec![], pair(), full] {
        assert_eq!(decode(&encode(&servers).unwrap()).unwrap(), servers);
    }
}

#[test]
fn damaged() {
    let mut block = encode(&pair()).unwrap();
    for len in 0..block.len() {
        assert!(matches!(decode(&block[..len]), Err(Status::Data)));
    }
    for bit in 0..block.len() * 8 {
        block[bit / 8] ^= 1 << (bit % 8);
        assert!(matches!(decode(&block), Err(Status::Data)));
        block[bit / 8] ^= 1 << (bit % 8);
    }
}

#[test]
fn invalid_with_good_checksum() {
    let mut body = encode(&pair()).unwrap();
    body.truncate(body.len() - 8);
    let rejected = |mut b: Vec<u8>| {
        b.extend(checksum(&b));
        assert!(matches!(decode(&b), Err(Status::Data)));
    };
    // Version, count, name length, name bytes and boolean tags.
    for (index, value) in [
        (4, 2),
        (5, 65),
        (6, 0),
        (6, 255),
        (7, b' '),
        (7, 127),
        (7, 255),
        (20, 2),
        (29, 2),
        (39, 2),
    ] {
        let mut invalid = body.clone();
        invalid[index] = value;
        rejected(invalid)
    }
    body.push(0);
    rejected(body);
}

#[test]
fn restored_client() {
    use super::super::{Client, ClientConfig, huitzil_client_restore, huitzil_client_save};
    let mut a = Client::new(ClientConfig::default()).unwrap();
    let mut b = Client::new(ClientConfig::default()).unwrap();
    let now = date(SystemTime::now()).unwrap();
    let mut servers = pair();
    for s in &mut servers {
        s.until = UNIX_EPOCH + Duration::from_millis(now + 3600000);
        if s.persist {
            s.rests_until = Some(s.until)
        }
    }
    let original = encode(&servers).unwrap();
    assert_eq!(
        huitzil_client_restore(&mut a, original.as_ptr(), original.len() as _),
        0
    );
    let mut out = [0; 256];
    let mut size = 0;
    assert_eq!(
        huitzil_client_save(&mut a, out.as_mut_ptr(), out.len() as _, &mut size),
        0
    );
    assert_eq!(huitzil_client_restore(&mut b, out.as_ptr(), size), 0);
    if !cfg!(feature = "http3") {
        servers.clear()
    }
    assert_eq!(decode(&out[..size as usize]).unwrap(), servers);
    assert_eq!(b.client.http3_servers(), servers);
    // A bad second record must not add even the first to a fresh client.
    let mut fresh = Client::new(ClientConfig::default()).unwrap();
    let mut damaged = original;
    damaged.truncate(damaged.len() - 9);
    damaged.extend(checksum(&damaged));
    assert_eq!(
        huitzil_client_restore(&mut fresh, damaged.as_ptr(), damaged.len() as _),
        Status::Data as i32
    );
    assert!(fresh.client.http3_servers().is_empty());
}
