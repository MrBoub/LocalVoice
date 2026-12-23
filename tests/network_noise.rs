//! Rubbish on the port (another program, a broken switch, somebody
//! playing) must not crash the app, end the session or be heard.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use localvoice::audio::sim::{Signal, SimBackend, SimDevice};
use localvoice::crypto::{decode_handshake, Identity};
use localvoice::engine::{Engine, EngineConfig};
use localvoice::link::LinkStatus;
use localvoice::protocol::{Beacon, Header};

struct Rng(u64);
impl Rng {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((self.0 >> 33) as usize) % below.max(1)
    }
    fn byte(&mut self) -> u8 {
        self.next(256) as u8
    }

    /// A damaged copy of a real packet, or rubbish.
    fn mangle(&mut self, real: &[Vec<u8>]) -> Vec<u8> {
        if real.is_empty() || self.next(5) == 0 {
            let n = self.next(1400);
            return (0..n).map(|_| self.byte()).collect();
        }
        let mut p = real[self.next(real.len())].clone();
        match self.next(5) {
            0 => p.truncate(self.next(p.len() + 1)),
            1 => (0..self.next(300)).for_each(|_| p.push(self.byte())),
            // Only behind the first bytes: gets further into the parsers.
            2 if p.len() > 16 => (0..4).for_each(|_| {
                let at = 12 + self.next(p.len() - 12);
                p[at] = self.byte();
            }),
            _ => (0..1 + self.next(3)).for_each(|_| {
                let at = self.next(p.len());
                p[at] ^= 1 << self.next(8);
            }),
        }
        p
    }
}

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

#[test]
fn rubbish_does_not_disturb_a_conversation() {
    let ids = [Identity::generate().unwrap(), Identity::generate().unwrap()];
    let keys = [*ids[0].public_key(), *ids[1].public_key()];
    let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
    // front[i] is the address at which the other PC sees PC i.
    let front = [Arc::new(bind()), Arc::new(bind())];
    let addr = |i: usize| -> SocketAddr { front[i].local_addr().unwrap() };
    let backend = || {
        SimBackend::new(
            SimDevice::new("mic", 480, 0.0),
            SimDevice::new("out", 480, 0.0),
            Box::new(Silence),
        )
    };
    let backs = [backend(), backend()];
    let [id0, id1] = ids;
    let start = |i: usize, id| {
        let cfg = EngineConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            beacon_targets: vec![addr(1 - i)],
            advertise_port: Some(addr(i).port()),
            paired_peer: Some(keys[1 - i]),
            volume: 1.0,
            sensitivity: 0.0,
        };
        Engine::start(cfg, id, &backs[i]).unwrap()
    };
    let engines = [start(0, id0), start(1, id1)];
    let real = [engines[0].local_addr, engines[1].local_addr];

    // The relay keeps a sample of everything the PCs say to each other.
    let stop = Arc::new(AtomicBool::new(false));
    let heard = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let relays: Vec<_> = (0..2)
        .map(|to| {
            let (rx, tx) = (front[to].clone(), front[1 - to].clone());
            let (stop, heard) = (stop.clone(), heard.clone());
            let dest = real[to];
            std::thread::spawn(move || {
                rx.set_read_timeout(Some(Duration::from_millis(20)))
                    .unwrap();
                let mut buf = [0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((n, _)) = rx.recv_from(&mut buf) else {
                        continue;
                    };
                    let mut h = heard.lock().unwrap();
                    if h.len() < 60 || n != h[h.len() - 1].len() && h.len() < 400 {
                        h.push(buf[..n].to_vec());
                    }
                    drop(h);
                    let _ = tx.send_to(&buf[..n], dest);
                }
            })
        })
        .collect();

    let connected = || {
        engines
            .iter()
            .all(|e| e.state().link == LinkStatus::Connected)
    };
    wait_for("connection", || {
        connected() && engines.iter().all(|e| e.snapshot().received > 20)
    });
    std::thread::sleep(Duration::from_millis(1500));
    let before = [0, 1].map(|i: usize| engines[i].snapshot());

    // 4 s of rubbish: from the other PC's own address and from a stranger.
    let samples = heard.lock().unwrap().clone();
    assert!(samples.len() >= 60);
    let stranger = bind();
    let mut rng = Rng(7);
    let (t, mut sent) = (Instant::now(), 0);
    while t.elapsed() < Duration::from_secs(4) {
        for _ in 0..4 {
            let to = rng.next(2);
            let p = rng.mangle(&samples);
            let from = if rng.next(3) == 0 {
                &stranger
            } else {
                &*front[1 - to]
            };
            let _ = from.send_to(&p, real[to]);
            sent += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
        assert!(connected(), "connection lost after {sent} packets");
    }
    for i in 0..2 {
        let (was, now) = (&before[i], engines[i].snapshot());
        let got = now.received - was.received;
        println!(
            "pc {i}: {sent} rubbish packets, {} rejected; audio {got} received, concealed {}, underruns {}",
            now.rejected - was.rejected,
            now.concealed - was.concealed,
            now.underruns - was.underruns
        );
        assert_eq!(now.sessions, was.sessions, "session was replaced");
        assert!(got > 3500, "audio got lost");
        assert_eq!(engines[i].state().paired_key, Some(keys[1 - i]));
        assert!(engines[i].state().notice.is_none());
    }

    stop.store(true, Ordering::Relaxed);
    for r in relays {
        r.join().unwrap();
    }
    for e in engines {
        e.stop();
    }
}

#[test]
fn parsers_take_anything() {
    let text = localvoice::remote::encode(&localvoice::remote::RemoteMsg::State {
        state: Default::default(),
    })
    .unwrap();
    let mut rng = Rng(3);
    let samples = [text];
    for _ in 0..60_000 {
        let p = rng.mangle(&samples);
        let _ = localvoice::remote::decode(&p);
        let _ = Header::parse(&p);
        let _ = Beacon::decode(&p);
        let _ = decode_handshake(&p);
        let _ = localvoice::protocol::foreign_beacon_version(&p);
        let _ = localvoice::config::Config::from_toml(&String::from_utf8_lossy(&p));
    }
}
