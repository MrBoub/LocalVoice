//! "Rondetijd meten" end to end: two real engines (simulated sound cards,
//! UDP via localhost), the measure_start/stop protocol, B's gate bypass and
//! its time-out, and the measured round trip against the simulation's
//! ground truth.

use std::time::{Duration, Instant};

use localvoice::audio::sim::{SimBackend, SimDevice};
use localvoice::crypto::Identity;
use localvoice::engine::{Engine, EngineConfig};
use localvoice::harness::{self, GatedSine};
use localvoice::link::LinkStatus;
use localvoice::measure::{self, Initiator, Progress};
use localvoice::remote::{decode, RemoteMsg, RemoteSet};

#[test]
fn round_trip_matches_simulated_chain() {
    let mut failed = Vec::new();
    for s in harness::round_trip_scenarios() {
        match harness::run_round_trip(&s) {
            Ok(r) => {
                r.print();
                if !r.passed() {
                    failed.push(r.name.clone());
                }
            }
            Err(e) => failed.push(format!("{}: {e}", s.name)),
        }
    }
    assert!(failed.is_empty(), "gefaalde scenario's: {failed:?}");
}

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

fn wait(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

struct Pair {
    a: Engine,
    b: Engine,
    be_a: SimBackend,
    be_b: SimBackend,
}

fn pair() -> Pair {
    let dev = |n| SimDevice::new(n, 480, 0.0);
    let be_a = SimBackend::new(dev("a"), dev("a"), Box::new(GatedSine::default()));
    let be_b = SimBackend::new(dev("b"), dev("b"), Box::new(GatedSine::default()));
    let (ia, ib) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (ka, kb) = (*ia.public_key(), *ib.public_key());
    let a = engine(kb, ia, &be_a);
    let b = engine(ka, ib, &be_b);
    a.set_beacon_targets(vec![b.local_addr]);
    b.set_beacon_targets(vec![a.local_addr]);
    assert!(wait(Duration::from_secs(5), || a.state().link
        == LinkStatus::Connected
        && b.state().link == LinkStatus::Connected));
    Pair { a, b, be_a, be_b }
}

/// B enforces its own time-out: no MeasureStop needed.
#[test]
fn remote_bypass_ends_after_timeout_without_stop() {
    let p = pair();
    let b = &p.b;
    let before = Instant::now();
    b.begin_remote_measure(Duration::from_millis(400));
    assert!(b.remote_measure_active());
    assert!(wait(Duration::from_secs(1), || b.gate_bypassed()));
    // Learning frozen: nothing changes while bypassed (the mic carries a
    // loud tone half the time).
    let frozen = b.gate_snapshot();
    std::thread::sleep(Duration::from_millis(200));
    if b.gate_bypassed() {
        assert_eq!(b.gate_snapshot(), frozen, "gate learned during bypass");
    }
    assert!(wait(Duration::from_secs(2), || !b.gate_bypassed()));
    let took = before.elapsed();
    assert!(!b.remote_measure_active());
    assert!(
        took >= Duration::from_millis(390) && took < Duration::from_millis(1000),
        "bypass ended after {took:?}"
    );
    // More than 10 s is never granted.
    b.begin_remote_measure(Duration::from_secs(3600));
    assert!(b.remote_measure_active());
    b.end_remote_measure();
    assert!(!b.remote_measure_active() && !b.gate_bypassed());
    p.a.stop();
    p.b.stop();
}

#[test]
fn audio_restart_and_link_loss_end_the_bypass() {
    let p = pair();
    let b = &p.b;
    b.begin_remote_measure(Duration::from_secs(8));
    assert!(wait(Duration::from_secs(1), || b.gate_bypassed()));
    b.restart_audio(&p.be_b).unwrap();
    assert!(!b.remote_measure_active() && !b.gate_bypassed());

    // Link loss: A goes away, B's link drops and the bypass with it.
    b.begin_remote_measure(Duration::from_secs(8));
    assert!(wait(Duration::from_secs(1), || b.gate_bypassed()));
    p.a.stop();
    assert!(wait(Duration::from_secs(8), || b.state().link
        != LinkStatus::Connected));
    assert!(!b.remote_measure_active());
    assert!(wait(Duration::from_secs(1), || !b.gate_bypassed()));
    p.b.stop();
    drop(p.be_a);
}

/// Measurement requests are refused without the "Op afstand" box, and
/// remote setting changes are refused while one runs.
#[test]
fn permission_and_settings_lock() {
    let p = pair();
    let (a, b) = (&p.a, &p.b);
    let pump = |allow_b: bool, init: &mut Initiator| {
        while let Some(m) = a.poll_control().and_then(|x| decode(&x)) {
            measure::dispatch(a, true, Some(init), &m);
        }
        while let Some(m) = b.poll_control().and_then(|x| decode(&x)) {
            measure::dispatch(b, allow_b, None, &m);
        }
    };
    // B does not allow it.
    let mut init = Initiator::start(a, 1);
    let mut res = Progress::Waiting;
    assert!(wait(Duration::from_secs(5), || {
        pump(false, &mut init);
        res = init.poll(a);
        !matches!(res, Progress::Waiting)
    }));
    assert_eq!(res, Progress::Failed(measure::DECLINED.into()));
    assert!(!b.remote_measure_active());

    // B allows it: gate opens, settings are locked until the stop.
    assert!(measure::set_blocked(b).is_none());
    let mut init = Initiator::start(a, 2);
    assert!(wait(Duration::from_secs(5), || {
        pump(true, &mut init);
        init.poll(a);
        b.remote_measure_active()
    }));
    assert!(measure::set_blocked(b).is_some());
    let reply = measure::respond(
        b,
        true,
        &RemoteMsg::Set {
            change: RemoteSet::Volume { value: 0.1 },
        },
    );
    assert_eq!(reply, None, "Set is not a measurement message");
    // Cancel on A sends MeasureStop: B's gate is normal again.
    init.cancel(a);
    assert!(wait(Duration::from_secs(2), || {
        pump(true, &mut init);
        !b.remote_measure_active() && !b.gate_bypassed()
    }));
    assert!(measure::set_blocked(b).is_none());
    p.a.stop();
    p.b.stop();
    drop(p.be_a);
}

/// A's own audio restart aborts its measurement.
#[test]
fn initiator_aborts_on_its_audio_restart() {
    let p = pair();
    let (a, b) = (&p.a, &p.b);
    let mut init = Initiator::start(a, 3);
    let mut res = Progress::Waiting;
    assert!(wait(Duration::from_secs(5), || {
        while let Some(m) = a.poll_control().and_then(|x| decode(&x)) {
            measure::dispatch(a, true, Some(&mut init), &m);
        }
        while let Some(m) = b.poll_control().and_then(|x| decode(&x)) {
            measure::dispatch(b, true, None, &m);
        }
        res = init.poll(a);
        matches!(res, Progress::Running(_))
    }));
    a.restart_audio(&p.be_a).unwrap();
    assert_eq!(
        init.poll(a),
        Progress::Failed("Afgebroken: audio herstart".into())
    );
    p.a.stop();
    p.b.stop();
}
