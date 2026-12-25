// SPDX-License-Identifier: MPL-2.0
use super::*;

const HOST: &str = "film.example";
const NOW: SystemTime = SystemTime::UNIX_EPOCH;
const RTT: Duration = Duration::from_millis(20);

fn learn(store: &Alternatives, port: u16, field: &str) {
    store.learn(HOST, port, std::iter::once(field.as_bytes()), 0, NOW);
}

#[test]
fn first_acceptable_member() {
    for (field, expected) in [
        (r#"h3=":1""#, Some(1)),
        (r#"h3="FILM.example:65535""#, Some(65535)),
        (r#"h3="other.example:2", h3=":3", h3=":4""#, Some(3)),
        (r#"h3=":0", h3=":65536", h3=":+1", h3=":0002""#, Some(2)),
        (r#"h3=":999999999999999999999999999""#, None),
        (r#"h3=":3";ma=0,h3=":5""#, Some(5)),
        (r#"h3-29=":1", hq=":2", H3=":3", %68%33=":4""#, Some(4)),
        (r#"h%33=":3""#, Some(3)),
        (r#"%683=":2""#, Some(2)),
        (r#"h3%00=":3", %h3=":2", h3="other:4""#, None),
        (r#"h2=":2", bad, h3=":3";broken, h3=":4""#, Some(4)),
        (r#"h3=":3";ma=bad,h3=":5""#, Some(5)),
        (r#"h3=":\4";x="a\",;=\\b";ma="5""#, Some(4)),
        (r#"clear,h3=":3",clear"#, Some(3)),
        (" \th3=\":5\"\t; \tx=y \t", Some(5)),
        ("h3=\":4\";x=\"\x7f\",h3=\":5\"", Some(5)),
        (r#"h3=":4";x="unterminated"#, None),
        (r#"h3=:4,h3 =":5",h3=":3";ma =4"#, None),
    ] {
        let store = Alternatives::default();
        learn(&store, 443, field);
        assert_eq!(
            store.find(HOST, 443, NOW, Instant::now()).map(|o| o.port),
            expected,
            "{field}"
        );
    }
}

#[test]
fn ipv6_needs_brackets() {
    let store = Alternatives::default();
    let host = "2001:db8::1";
    let fields = [
        br#"h3="2001:db8::1:1""#.as_slice(),
        br#"h3="[2001:DB8::1]:2""#,
        br#"h3=":3""#,
    ];
    store.learn(host, 443, fields.into_iter(), 0, NOW);
    assert_eq!(store.find(host, 443, NOW, Instant::now()).unwrap().port, 2);
}

#[test]
fn only_valid_fields_replace_an_offer() {
    let store = Alternatives::default();
    let present = || store.find(HOST, 443, NOW, Instant::now()).is_some();
    learn(&store, 443, r#"h3=":5""#);
    store.learn(HOST, 443, std::iter::empty(), 0, NOW);
    assert!(present());
    for header in [
        "",
        "Clear",
        "clear, bad",
        "clear,",
        "bad,bad",
        "h3=\"",
        "h3=\":2\";x",
    ] {
        learn(&store, 443, header);
        assert!(present(), "{header}");
    }
    for header in [
        "\tclear ",
        r#"h2=":2""#,
        r#"h3="other:4""#,
        r#"h3=":1";ma=0"#,
    ] {
        learn(&store, 443, r#"h3=":5""#);
        learn(&store, 443, header);
        assert!(!present(), "{header}");
    }
}

#[test]
fn age_before_cap_and_first_parameter_wins() {
    for (params, age, seconds, persist) in [
        ("", 1, 86399, false),
        (";MA=7;ma=2;Persist=1;persist=0", 2, 5, true),
        (";ma=8;ma=bad;persist=01;persist=1", 0, 8, false),
        (";ma=3", 4, 0, false),
        (";ma=3", 3, 0, false),
        (";ma=90000", 4000, 86000, false),
        (
            ";ma=999999999999999999999999999999999999999999",
            u64::MAX,
            30 * 86400,
            false,
        ),
        (";ma=2592000", 0, 30 * 86400, false),
    ] {
        let store = Alternatives::default();
        let field = format!("h3=\":4\"{params}");
        store.learn(HOST, 443, std::iter::once(field.as_bytes()), age, NOW);
        store.connected(HOST, 443, 4, RTT, Instant::now());
        let end = NOW + Duration::from_secs(seconds);
        let saved = store.export(NOW);
        assert_eq!(
            saved.first().map(|s| (s.until, s.persist)),
            (seconds > 0).then_some((end, persist)),
            "{params}"
        );
        assert!(store.export(end).is_empty());
        assert!(store.find(HOST, 443, end, Instant::now()).is_none());
    }
}

#[test]
fn confirmation_belongs_to_one_port_and_network() {
    let store = Alternatives::default();
    let offer = || store.find(HOST, 443, NOW, Instant::now()).unwrap();
    learn(&store, 443, r#"h3=":3""#);
    assert!(store.export(NOW).is_empty());
    store.connected(HOST, 443, 3, RTT, Instant::now());
    learn(&store, 443, r#"h3=":3";ma=5"#);
    assert_eq!(offer().handshake, Some(RTT));
    learn(&store, 443, r#"h3=":4";persist=1"#);
    assert_eq!(offer().handshake, None);
    store.connected(HOST, 443, 4, RTT, Instant::now());
    learn(&store, 80, r#"h3=":4""#);
    store.network_changed();
    assert_eq!(offer().handshake, None);
    assert!(store.find(HOST, 80, NOW, Instant::now()).is_none());
    assert!(store.export(NOW).is_empty());
}

#[test]
fn one_caller_finds_out_whether_it_works() {
    let store = Alternatives::default();
    let clock = Instant::now();
    let unproven = |clock| store.unproven(HOST, 443, NOW, clock);
    let announce = |port: u16| learn(&store, 443, &format!("h3=\":{port}\";persist=1;ma=60"));
    assert_eq!(unproven(clock), None);
    announce(3);
    assert_eq!(store.unproven(HOST, 443, NOW + HOUR, clock), None);
    assert_eq!(unproven(clock), Some(3));
    announce(3);
    assert_eq!(unproven(clock), None);
    announce(4);
    assert_eq!(unproven(clock), Some(4));
    store.failed(HOST, 443, None, clock);
    assert_eq!(unproven(clock), None);
    assert_eq!(unproven(clock + HOUR), Some(4));
    store.network_changed();
    assert_eq!(unproven(clock), Some(4));
    store.connected(HOST, 443, 4, RTT, Instant::now());
    assert_eq!(unproven(clock), None);
}

#[test]
fn concurrent_failures_count_once_and_announcements_do_not_reset_them() {
    let store = Alternatives::default();
    let announce = || learn(&store, 443, r#"h3=":3";persist=1"#);
    let find = |clock| store.find(HOST, 443, NOW, clock);
    let mut clock = Instant::now();
    announce();
    store.connected(HOST, 443, 3, RTT, Instant::now());
    for wait in [HOUR, DAY, DAY] {
        store.failed(HOST, 443, None, clock);
        store.failed(HOST, 443, None, clock + RTT);
        assert!(store.export(NOW).is_empty());
        learn(&store, 443, "clear");
        announce();
        clock += wait;
        assert!(find(clock - RTT).is_none());
        assert_eq!(find(clock).unwrap().handshake, None);
    }
    store.network_changed();
    store.failed(HOST, 443, None, clock);
    assert!(find(clock + HOUR).is_some());
}

/// Several connections are made at once, and one of them can get through after others were refused.
#[test]
fn a_late_handshake_does_not_undo_a_failure() {
    let store = Alternatives::default();
    let mut clock = Instant::now();
    let find = |clock| store.find(HOST, 443, NOW, clock);
    learn(&store, 443, r#"h3=":3""#);
    for wait in [HOUR, DAY] {
        store.connected(HOST, 443, 3, RTT, clock);
        store.failed(HOST, 443, None, clock);
        store.connected(HOST, 443, 3, RTT, clock + RTT);
        assert!(find(clock + RTT).is_none());
        clock += wait;
        assert!(find(clock - RTT).is_none());
        assert_eq!(find(clock).unwrap().handshake, None);
    }
    // Only a film shows that it works again.
    store.connected(HOST, 443, 3, RTT, clock);
    store.reached(HOST, 443, true, 1e6, NOW);
    store.failed(HOST, 443, None, clock);
    assert!(find(clock + HOUR).is_some());
}

#[test]
fn clearly_slower_twice_in_a_row() {
    let store = Alternatives::default();
    let film = |quic, rate| store.reached(HOST, 443, quic, rate, NOW);
    let used = |now| store.find(HOST, 443, now, Instant::now()).is_some();
    film(false, 1e6);
    learn(&store, 443, r#"h3=":3";persist=1"#);
    store.connected(HOST, 443, 3, RTT, Instant::now());
    for _ in 0..3 {
        film(true, 1e5);
    }
    assert!(used(NOW), "nothing to compare with");
    film(false, 1e6);
    for rate in [6e5, 7e5, 6e5, 7e5] {
        film(true, rate);
    }
    assert!(used(NOW));
    // The line got slower for both.
    film(false, 6e5);
    film(true, 6e5);
    film(true, 6e5);
    assert!(used(NOW));
    film(true, 5e5);
    film(false, 8e5);
    film(true, 5e5);
    assert!(!used(NOW));
    // The server repeats its offer with each film.
    let later = NOW + DAY - RTT;
    store.learn(HOST, 443, std::iter::once(&br#"h3=":3""#[..]), 0, later);
    assert!(!used(later));
    assert!(used(NOW + DAY));
}

#[test]
fn another_network_needs_another_comparison() {
    let store = Alternatives::default();
    learn(&store, 443, r#"h3=":3";persist=1"#);
    let film = |quic, rate| store.reached(HOST, 443, quic, rate, NOW);
    film(false, 1e6);
    film(true, 6e5);
    film(true, 6e5);
    let used = || store.find(HOST, 443, NOW, Instant::now()).is_some();
    assert!(!used());
    store.network_changed();
    assert!(used());
    film(true, 1e5);
    film(true, 1e5);
    assert!(used());
}

#[test]
fn slower_films_count_after_a_restart() {
    let mut store = Alternatives::default();
    learn(&store, 443, r#"h3=":3""#);
    store.reached(HOST, 443, false, 1e7, NOW);
    store.connected(HOST, 443, 3, RTT, Instant::now());
    let restart = |s: &Alternatives| {
        let again = Alternatives::default();
        again.restore(s.export(NOW), NOW);
        again
    };
    let used = |s: &Alternatives| s.find(HOST, 443, NOW, Instant::now()).is_some();
    for films in 0..2 {
        assert!(used(&store), "{films}");
        store = restart(&store);
        store.reached(HOST, 443, true, 1e6, NOW);
    }
    assert!(!used(&store));
    store = restart(&store);
    assert!(!used(&store));
    assert!(store.unproven(HOST, 443, NOW, Instant::now()).is_none());
    // The clock was wrong when that was saved, or somebody changed it.
    let mut servers = store.export(NOW);
    (servers[0].rests_until, servers[0].slower_films) = (Some(NOW + 9 * DAY), 255);
    let store = Alternatives::default();
    store.restore(servers, NOW);
    let server = &store.export(NOW)[0];
    assert_eq!(server.rests_until, Some(NOW + DAY));
    assert_eq!(server.slower_films, 1);
}

/// An evening off, and the server is still known.
#[test]
fn a_server_is_known_as_long_as_it_says() {
    let store = Alternatives::default();
    learn(&store, 443, r#"h3=":3";ma=2592000"#);
    store.connected(HOST, 443, 3, RTT, Instant::now());
    let later = NOW + 3 * DAY;
    let again = Alternatives::default();
    again.restore(store.export(NOW), later);
    for store in [store, again] {
        let offer = store.find(HOST, 443, later, Instant::now());
        assert_eq!(offer.and_then(|o| o.handshake), Some(RTT));
    }
}

fn saved(port: u16) -> Http3Server {
    Http3Server {
        host: HOST.into(),
        port,
        http3_port: 4,
        until: NOW + MONTH * 2,
        persist: true,
        handshake: RTT,
        tcp_speed: Some(5_000_000),
        slower_films: 0,
        rests_until: None,
    }
}

#[test]
fn restore_filters_caps_and_respects_live_state() {
    let store = Alternatives::default();
    learn(&store, 1, r#"h3=":9""#);
    learn(&store, 2, "clear");
    store.restore(
        [
            saved(0),
            saved(1),
            saved(2),
            Http3Server {
                until: NOW,
                ..saved(3)
            },
            Http3Server {
                host: String::new(),
                ..saved(4)
            },
            Http3Server {
                http3_port: 0,
                ..saved(5)
            },
            saved(6),
            saved(6),
        ],
        NOW,
    );
    assert_eq!(
        store.export(NOW),
        [Http3Server {
            until: NOW + MONTH,
            ..saved(6)
        }]
    );
    assert_eq!(store.find(HOST, 1, NOW, Instant::now()).unwrap().port, 9);
    assert!(store.find(HOST, 2, NOW, Instant::now()).is_none());
    assert_eq!(
        store.find(HOST, 6, NOW, Instant::now()).unwrap().handshake,
        Some(RTT)
    );
}

#[test]
fn recent_use_decides_eviction() {
    let store = Alternatives::default();
    store.restore((1..=65).map(saved), NOW);
    let ports = || store.export(NOW).iter().map(|s| s.port).collect::<Vec<_>>();
    assert_eq!(ports(), (1..=64).collect::<Vec<_>>());
    store.find(HOST, 64, NOW, Instant::now()).unwrap();
    store.connected(HOST, 63, 4, RTT, Instant::now());
    learn(&store, 62, r#"h3=":4""#);
    store.failed(HOST, 61, None, Instant::now());
    learn(&store, 65, r#"h3=":4""#);
    assert_eq!(&ports()[..3], &[62, 63, 64]);
    assert!(store.find(HOST, 60, NOW, Instant::now()).is_none());
    assert!(store.find(HOST, 61, NOW, Instant::now() + HOUR).is_some());
}

#[test]
fn client_shares_confirmed_servers_only_with_http3() {
    let client = crate::HttpClient::new(&Default::default()).unwrap();
    let server = Http3Server {
        until: SystemTime::now() + HOUR,
        ..saved(443)
    };
    assert!(!format!("{server:?}").contains(HOST));
    client.clone().restore_http3_servers(vec![server.clone()]);
    if cfg!(feature = "http3") {
        assert_eq!(client.http3_servers(), [server]);
    } else {
        assert!(client.http3_servers().is_empty());
    }
}

#[test]
fn a_late_handshake_confirms_only_its_own_port() {
    let store = Alternatives::default();
    learn(&store, 443, r#"h3=":3""#);
    assert_eq!(store.unproven(HOST, 443, NOW, Instant::now()), Some(3));
    // Another film hears of a new port before that handshake is complete.
    learn(&store, 443, r#"h3=":4""#);
    store.connected(HOST, 443, 3, RTT, Instant::now());
    let offer = store.find(HOST, 443, NOW, Instant::now()).unwrap();
    assert_eq!((offer.port, offer.handshake), (4, None));
    // Its failure doesn't count either.
    store.connected(HOST, 443, 4, RTT, Instant::now());
    store.failed(HOST, 443, Some(3), Instant::now());
    assert_eq!(store.export(NOW).len(), 1);
    store.failed(HOST, 443, Some(4), Instant::now());
    assert!(store.find(HOST, 443, NOW, Instant::now()).is_none());
}
