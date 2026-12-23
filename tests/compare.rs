//! "Automatisch vergelijken" end to end: two real engines, simulated sound
//! cards, the other PC's chirps through our headset and microphone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use localvoice::audio::sim::{SimBackend, SimDevice};
use localvoice::compare::{self, Action, Comparison, Health, Helper, Measured, Outcome, Setup};
use localvoice::crypto::Identity;
use localvoice::engine::{Engine, EngineConfig};
use localvoice::experiments::Experiments;
use localvoice::harness::{AcousticLoop, GatedSine};
use localvoice::link::LinkStatus;
use localvoice::measure;
use localvoice::remote::{decode, RemoteMsg};

fn engine(peer: [u8; 32], id: Identity, be: &SimBackend) -> Engine {
    let cfg = EngineConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        beacon_targets: vec![],
        advertise_port: None,
        paired_peer: Some(peer),
        volume: 1.0,
        sensitivity: 0.0,
    };
    Engine::start(cfg, id, be).unwrap()
}

#[test]
fn compares_on_the_users_kind_of_pcs() {
    // PC1: 3 ms microphone. PC2 (where the test runs): 10 ms headset.
    let quiet = || Box::new(GatedSine::default());
    let be1 = SimBackend::new(
        SimDevice::new("mic PC1", 144, 25.0).exclusive(),
        SimDevice::new("headset PC1", 144, 25.0).exclusive(),
        quiet(),
    );
    let be2 = SimBackend::new(
        SimDevice::new("mic PC2", 144, -15.0).exclusive(),
        SimDevice::new("headset PC2", 480, -15.0),
        quiet(),
    );
    let on = Arc::new(AtomicBool::new(true));
    be2.set_signal(Box::new(AcousticLoop::new(&be2, on.clone(), 0.0003, 0.5)));
    let (i1, i2) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (k1, k2) = (*i1.public_key(), *i2.public_key());
    let pc1 = engine(k2, i1, &be1);
    let pc2 = engine(k1, i2, &be2);
    pc1.set_beacon_targets(vec![pc2.local_addr]);
    pc2.set_beacon_targets(vec![pc1.local_addr]);

    let connected =
        |e: &Engine| e.state().link == LinkStatus::Connected && e.snapshot().received > 100;
    let t0 = Instant::now();
    while !(connected(&pc1) && connected(&pc2)) {
        assert!(t0.elapsed() < Duration::from_secs(10), "no connection");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Exclusive = no late write or RAW here (Windows only): three steps.
    let setup = Setup {
        render_exclusive: true,
        render_period: 480,
        remote_period: 144,
    };
    let original = Experiments {
        robust_trough: true,
        ..Default::default()
    };
    let settle = Duration::from_secs(6);
    let mut c = Comparison::new(original, &setup, settle, 1).unwrap();
    let mut helper: Option<Helper> = None;
    let mut applied = Vec::new();
    let mut outcome: Option<Outcome> = None;
    // The same steps as the app's control thread, on both PCs. PC2 does not
    // allow remote changes: its own test must work all the same.
    while outcome.is_none() {
        assert!(t0.elapsed() < Duration::from_secs(120), "never finished");
        while let Some(m) = pc1.poll_control().and_then(|b| decode(&b)) {
            let init = helper.as_mut().map(|h| &mut h.initiator);
            if !measure::dispatch(&pc1, true, init, &m) {
                if let RemoteMsg::MeasureAsk { id } = m {
                    helper = Helper::start(&pc1, true, id);
                }
            }
        }
        if helper.as_mut().is_some_and(|h| !h.poll(&pc1)) {
            helper = None;
        }
        while let Some(m) = pc2.poll_control().and_then(|b| decode(&b)) {
            if measure::dispatch(&pc2, true, None, &m) {
                continue;
            }
            if let RemoteMsg::MeasureResult {
                id,
                ms,
                spread_ms,
                reliable,
                declined,
            } = m
            {
                let m = Measured {
                    ms: ms.map(f64::from),
                    spread_ms: f64::from(spread_ms),
                    reliable,
                    declined,
                };
                c.on_result(id, m);
            }
        }
        let s = pc2.snapshot();
        let health = Health {
            connected: pc2.state().link == LinkStatus::Connected,
            glitches: s.underruns + s.concealed,
            delays_ms: [s.latency_ms(), pc1.snapshot().latency_ms()],
        };
        match c.poll(Instant::now(), health) {
            Action::Nothing => {}
            Action::Apply(e) => {
                applied.push(e);
                pc2.set_experiments(e);
                pc2.restart_audio(&be2).unwrap();
            }
            Action::Ask(id) => compare::send_ask(&pc2, id),
            Action::Finished(o) => outcome = Some(o),
            Action::Failed(why) => panic!("{why}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    on.store(false, Ordering::Relaxed);
    let o = outcome.unwrap();
    println!("{}", o.report());
    assert_eq!(c.original, original);
    assert_eq!(applied.len(), 3);
    assert!(applied[1].lattice_reserve && !applied[0].lattice_reserve);
    // The numbers move with the scheduler of the test machine, so only what
    // must hold on any machine: every step measured something believable.
    for r in &o.rows {
        if let Some(ms) = r.ms {
            assert!((10.0..150.0).contains(&ms), "{ms}");
        }
    }
    assert!(
        o.rows.iter().filter(|r| r.ms.is_some()).count() >= 2,
        "hardly anything measured: {o:?}"
    );
    pc1.stop();
    pc2.stop();
}
