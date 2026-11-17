//! End-to-end check of the network audio path over a real UDP socket
//! (localhost): encode -> send -> receive -> decode -> playout. No audio
//! device involved, so this runs on any OS.

use std::net::UdpSocket;
use std::time::Duration;

use localvoice::playout::Playout;
use localvoice::protocol::{
    decode_audio, encode_audio, Frame, Header, PacketType, AUDIO_PACKET_LEN, FRAME_SAMPLES,
    SAMPLE_RATE,
};

#[test]
fn sine_survives_the_udp_path() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dest = rx.local_addr().unwrap();

    // 1 s of a 440 Hz sine, sent as 200 frames of 5 ms.
    let frames = 200u64;
    let mut sample = 0usize;
    let mut packet = [0u8; AUDIO_PACKET_LEN];
    let mut playout = Playout::new();
    playout.set_render_period(480);
    let mut out = vec![0i16; FRAME_SAMPLES];
    let mut rendered = Vec::new();
    let mut buf = [0u8; 2048];

    for seq in 0..frames {
        let mut frame: Frame = [0; FRAME_SAMPLES];
        for s in frame.iter_mut() {
            let t = sample as f32 / SAMPLE_RATE as f32;
            *s = ((t * 440.0 * std::f32::consts::TAU).sin() * 10_000.0) as i16;
            sample += 1;
        }
        encode_audio(seq, 480, &frame, &mut packet);
        tx.send_to(&packet, dest).unwrap();

        let (n, _) = rx.recv_from(&mut buf).expect("packet lost on localhost");
        let (h, payload) = Header::parse(&buf[..n]).unwrap();
        assert_eq!(h.kind, PacketType::Audio);
        let mut got: Frame = [0; FRAME_SAMPLES];
        assert_eq!(decode_audio(payload, &mut got), Some(480));
        assert_eq!(got, frame, "payload corrupted");
        playout.push(h.counter, 480, &got);

        playout.render(&mut out);
        rendered.extend_from_slice(&out);
    }

    assert_eq!(playout.jb.stats.received, frames);
    assert_eq!(playout.stats.underruns, 0);
    // After start-up the output must carry the sine at roughly full level.
    let tail = &rendered[rendered.len() / 2..];
    let rms = (tail.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
    let expected = 10_000.0 / 2f64.sqrt();
    assert!(
        (rms - expected).abs() / expected < 0.05,
        "rms {rms:.0}, expected ~{expected:.0}"
    );
}
