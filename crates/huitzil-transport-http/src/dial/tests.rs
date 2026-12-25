// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

fn pair() -> [SocketAddr; 2] {
    [
        (Ipv6Addr::LOCALHOST, 1).into(),
        (Ipv4Addr::LOCALHOST, 1).into(),
    ]
}
fn timeout() -> io::Error {
    io::ErrorKind::TimedOut.into()
}
#[test]
fn dead_first() {
    let [a, b] = pair();
    let start = Instant::now();
    let (_, winner, rtt) = race(
        vec![a, b],
        start + Duration::from_millis(700),
        move |addr, left| {
            if addr == a {
                thread::sleep(left);
                return Err(timeout());
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(winner, b);
    assert!(start.elapsed() >= Duration::from_millis(240));
    assert!(rtt < Duration::from_millis(200));
}
#[test]
fn refused_first() {
    let [a, b] = pair();
    let (_, winner, _) = race(
        vec![a, b],
        Instant::now() + Duration::from_millis(200),
        move |addr, _| {
            if addr == a {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(winner, b);
}
#[test]
fn one_deadline() {
    let start = Instant::now();
    let result = race(
        pair().to_vec(),
        start + Duration::from_millis(400),
        |_, left| {
            thread::sleep(left);
            Err::<(), _>(timeout())
        },
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_millis(650));
}
#[test]
fn late_winner_closes() {
    struct Socket(SocketAddr, mpsc::Sender<SocketAddr>);
    impl Drop for Socket {
        fn drop(&mut self) {
            let _ = self.1.send(self.0);
        }
    }
    let (tx, rx) = mpsc::channel();
    let [a, b] = pair();
    let (release, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let (_socket, winner, _) = race(
        vec![a, b],
        Instant::now() + Duration::from_secs(2),
        move |addr, _| {
            if addr == a {
                let _ = wait
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_millis(800));
            }
            Ok(Socket(addr, tx.clone()))
        },
    )
    .unwrap();
    assert_eq!(winner, b);
    release.send(()).unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), a);
}
#[test]
fn remembered_address_goes_dead() {
    let d = Dialer::default();
    let [a, b] = pair();
    d.remember("", b);
    assert_eq!(d.order("", 1, &[a, b]), [b, a]);
    let (_, winner, _) = race(
        d.order("", 1, &[a, b]),
        Instant::now() + Duration::from_secs(1),
        move |addr, _| {
            if addr == b {
                return Err(timeout());
            }
            Ok(())
        },
    )
    .unwrap();
    d.remember("", winner);
    assert_eq!(d.order("", 1, &[b, a]), [a, b]);
    assert_eq!(d.order("", 1, &[b]), [b]);
}
#[test]
fn families_alternate_and_stop_at_eight() {
    let mut addrs = vec![];
    for i in 1..=9 {
        addrs.push(SocketAddr::from((Ipv6Addr::LOCALHOST, i)))
    }
    addrs.push(pair()[1]);
    let order = Dialer::default().order("", 1, &addrs);
    assert_eq!(order.len(), 8);
    assert_eq!(order[..2], pair());
}

#[test]
fn outage_repeats_a_single_address() {
    let start = Instant::now();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (n, _, rtt) = race(
        vec![pair()[0]],
        start + Duration::from_secs(3),
        move |_, left| {
            let n = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == 0 {
                thread::sleep(left);
                return Err(timeout());
            }
            Ok(n)
        },
    )
    .unwrap();
    assert_eq!(n, 1);
    assert!((Duration::from_secs(1)..Duration::from_millis(1700)).contains(&start.elapsed()));
    assert!(rtt < GAP);
}

#[test]
fn outage_refusals_end_the_race() {
    let start = Instant::now();
    let e = race(pair().to_vec(), start + Duration::from_secs(3), |_, _| {
        Err::<(), _>(io::ErrorKind::ConnectionRefused.into())
    })
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
    assert!(start.elapsed() < GAP);
}
