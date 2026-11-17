//! Two real engines (simulated sound cards) exchange remote-settings
//! messages over their encrypted session.

use std::time::{Duration, Instant};

use localvoice::audio::sim::{SimBackend, SimDevice};
use localvoice::crypto::Identity;
use localvoice::engine::{Engine, EngineConfig};
use localvoice::harness::GatedSine;
use localvoice::link::LinkStatus;
use localvoice::remote::{decode, encode, RemoteMsg, RemoteSet};

fn engine(paired: [u8; 32], id: Identity, be: &SimBackend) -> Engine {
    let cfg = EngineConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        beacon_targets: vec![],
        advertise_port: None,
        paired_peer: Some(paired),
        volume: 1.0,
        sensitivity: 0.0,
    };
    Engine::start(cfg, id, be).unwrap()
}

fn wait(mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn settings_messages_cross_the_encrypted_session() {
    let dev = |n| SimDevice::new(n, 480, 0.0);
    let be_a = SimBackend::new(dev("a"), dev("a"), Box::new(GatedSine::default()));
    let be_b = SimBackend::new(dev("b"), dev("b"), Box::new(GatedSine::default()));
    let (ia, ib) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (ka, kb) = (*ia.public_key(), *ib.public_key());
    let a = engine(kb, ia, &be_a);
    let b = engine(ka, ib, &be_b);
    a.set_beacon_targets(vec![b.local_addr]);
    b.set_beacon_targets(vec![a.local_addr]);
    assert!(wait(
        || a.state().link == LinkStatus::Connected && b.state().link == LinkStatus::Connected
    ));

    let msg = RemoteMsg::Set {
        change: RemoteSet::Sensitivity { value: -0.5 },
    };
    a.send_control(encode(&msg).unwrap());
    let mut got = None;
    assert!(wait(|| {
        got = b.poll_control();
        got.is_some()
    }));
    assert_eq!(decode(&got.unwrap()), Some(msg));
    // Keepalives and audio never show up as control messages.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(b.poll_control(), None);
    assert!(b.snapshot().received > 0, "audio still flows");

    a.stop();
    b.stop();
}
