//! A recorded (or duplicated) handshake packet must not end a live session.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use localvoice::audio::sim::{Signal, SimBackend, SimDevice};
use localvoice::crypto::{decode_handshake, HandshakeKind, Identity};
use localvoice::engine::{Engine, EngineConfig};
use localvoice::link::LinkStatus;
use localvoice::protocol::{Header, PacketType};

/// Which PC got the packet, and the packet.
type Recorded = (usize, Vec<u8>);

struct Silence;
impl Signal for Silence {
    fn generate(&mut self, _: u64, out: &mut [i16]) {
        out.fill(0);
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(10), "timeout: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn is_first_handshake(pkt: &[u8]) -> bool {
    matches!(Header::parse(pkt), Ok((h, payload))
        if h.kind == PacketType::Handshake
            && matches!(decode_handshake(payload), Ok((HandshakeKind::SessionMsg1, _))))
}

#[test]
fn replayed_handshake_leaves_the_session_alone() {
    let ids = [Identity::generate().unwrap(), Identity::generate().unwrap()];
    let keys = [*ids[0].public_key(), *ids[1].public_key()];
    let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
    // front[i] is the address at which the other PC sees PC i.
    let front = [Arc::new(bind()), Arc::new(bind())];
    let addr = |i: usize| -> SocketAddr { front[i].local_addr().unwrap() };
    let back = SimBackend::new(
        SimDevice::new("mic", 480, 0.0),
        SimDevice::new("out", 480, 0.0),
        Box::new(Silence),
    );
    let back2 = SimBackend::new(
        SimDevice::new("mic", 480, 0.0),
        SimDevice::new("out", 480, 0.0),
        Box::new(Silence),
    );
    let [id0, id1] = ids;
    let start = |i: usize, id, be: &SimBackend| {
        let cfg = EngineConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            beacon_targets: vec![addr(1 - i)],
            advertise_port: Some(addr(i).port()),
            paired_peer: Some(keys[1 - i]),
            volume: 1.0,
            sensitivity: 0.0,
        };
        Engine::start(cfg, id, be).unwrap()
    };
    let engines = [start(0, id0, &back), start(1, id1, &back2)];
    let real = [engines[0].local_addr, engines[1].local_addr];

    // The relay; remembers who got the first handshake message.
    let stop = Arc::new(AtomicBool::new(false));
    let recorded = Arc::new(Mutex::new(None::<Recorded>));
    let relays: Vec<_> = (0..2)
        .map(|to| {
            let (rx, tx) = (front[to].clone(), front[1 - to].clone());
            let (stop, recorded) = (stop.clone(), recorded.clone());
            let dest = real[to];
            std::thread::spawn(move || {
                rx.set_read_timeout(Some(Duration::from_millis(20)))
                    .unwrap();
                let mut buf = [0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((n, _)) = rx.recv_from(&mut buf) else {
                        continue;
                    };
                    if is_first_handshake(&buf[..n]) {
                        *recorded.lock().unwrap() = Some((to, buf[..n].to_vec()));
                    }
                    let _ = tx.send_to(&buf[..n], dest);
                }
            })
        })
        .collect();

    let connected = || {
        engines
            .iter()
            .all(|e| e.state().link == LinkStatus::Connected && e.snapshot().received > 20)
    };
    wait_for("connection", connected);
    std::thread::sleep(Duration::from_millis(100));
    let (victim, msg1) = recorded.lock().unwrap().clone().expect("a handshake");
    let before = [0, 1].map(|i: usize| engines[i].snapshot());

    // Replay it a few times over a second (the link timeout is shorter).
    for _ in 0..5 {
        front[1 - victim].send_to(&msg1, real[victim]).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(connected(), "the replay broke the connection");
    }
    for i in 0..2 {
        let now = engines[i].snapshot();
        assert_eq!(now.sessions, before[i].sessions, "session was replaced");
        assert_eq!(now.rejected, before[i].rejected, "packets were lost");
        assert!(now.received > before[i].received + 500);
    }

    // A real new session (the initiator starts over) still takes over.
    engines[1 - victim].network_changed();
    wait_for("the new session", || {
        engines[victim].snapshot().sessions > before[victim].sessions && connected()
    });

    stop.store(true, Ordering::Relaxed);
    for r in relays {
        r.join().unwrap();
    }
    for e in engines {
        e.stop();
    }
}
