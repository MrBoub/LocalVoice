//! A missing or broken sound device must not take the app down: the engine
//! starts without audio, says why, and picks the device up when it returns.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use localvoice::audio::backend::{AudioBackend, CaptureFn, RenderFn, StreamInfo};
use localvoice::audio::sim::{Signal, SimBackend, SimDevice};
use localvoice::crypto::Identity;
use localvoice::engine::{Engine, EngineConfig};

struct Silence;
impl Signal for Silence {
    fn generate(&mut self, _: u64, out: &mut [i16]) {
        out.fill(0);
    }
}

/// A sound card whose microphone or headset can be unplugged.
struct Flaky {
    sim: SimBackend,
    mic: AtomicBool,
    headset: AtomicBool,
}

impl AudioBackend for Flaky {
    fn start_capture(
        &self,
        stop: Arc<AtomicBool>,
        f: CaptureFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        if !self.mic.load(Ordering::Relaxed) {
            return Err("Capture: Element not found".into());
        }
        self.sim.start_capture(stop, f)
    }
    fn start_render(
        &self,
        stop: Arc<AtomicBool>,
        f: RenderFn,
    ) -> Result<(StreamInfo, JoinHandle<()>), String> {
        if !self.headset.load(Ordering::Relaxed) {
            return Err("Render: Element not found".into());
        }
        self.sim.start_render(stop, f)
    }
}

fn flaky(mic: bool, headset: bool) -> Flaky {
    let dev = |n| SimDevice::new(n, 480, 0.0);
    Flaky {
        sim: SimBackend::new(dev("mic"), dev("out"), Box::new(Silence)),
        mic: mic.into(),
        headset: headset.into(),
    }
}

fn start(be: &Flaky) -> Engine {
    let cfg = EngineConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        beacon_targets: vec![],
        advertise_port: None,
        paired_peer: None,
        volume: 1.0,
        sensitivity: 0.0,
    };
    Engine::start(cfg, Identity::generate().unwrap(), be)
        .expect("a missing sound device is not fatal")
}

#[test]
fn starts_without_a_microphone_and_recovers() {
    let be = flaky(false, true);
    let e = start(&be);
    assert!(!e.audio_alive(), "nothing runs yet, so the app retries");
    assert_eq!(
        e.state().audio_error.as_deref(),
        Some("Capture: Element not found")
    );

    be.mic.store(true, Ordering::Relaxed);
    e.restart_audio(&be).unwrap();
    assert!(e.audio_alive());
    assert_eq!(e.state().audio_error, None);
    assert!(e.state().capture.is_some());
    e.stop();
}

#[test]
fn losing_the_headset_later_is_reported_until_it_is_back() {
    let be = flaky(true, true);
    let e = start(&be);
    assert_eq!(e.state().audio_error, None);

    be.headset.store(false, Ordering::Relaxed);
    assert!(e.restart_audio(&be).is_err());
    assert!(!e.audio_alive());
    assert_eq!(
        e.state().audio_error.as_deref(),
        Some("Render: Element not found")
    );

    be.headset.store(true, Ordering::Relaxed);
    e.restart_audio(&be).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(e.audio_alive());
    assert_eq!(e.state().audio_error, None);
    e.stop();
}
