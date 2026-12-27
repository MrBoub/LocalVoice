//! Deterministic tests for [`Link`]: time is simulated, nothing sleeps.

use super::*;
use crate::protocol::PORT;

fn ms(v: u64) -> Time {
    Duration::from_millis(v)
}

fn fp(n: u8) -> Fingerprint {
    Fingerprint([n; 8])
}

fn addr(last: u8) -> SocketAddr {
    SocketAddr::from(([192, 168, 1, last], PORT))
}

fn beacon(fingerprint: Fingerprint, pairing_open: bool) -> Beacon {
    Beacon {
        fingerprint,
        pairing_open,
        port: PORT,
    }
}

/// Our identity in most tests: lower than `PEER`, so we initiate.
const ME: Fingerprint = Fingerprint([1; 8]);
const PEER: Fingerprint = Fingerprint([9; 8]);

fn paired_link() -> Link {
    let mut l = Link::new(ms(0), ME);
    l.add_paired(PEER);
    l
}

/// Polls every `step` ms in `[from, to)` and returns `(time ms, action)`.
fn run(link: &mut Link, from: u64, to: u64, step: u64) -> Vec<(u64, Action)> {
    let mut out = Vec::new();
    let mut t = from;
    while t < to {
        out.extend(link.poll(ms(t)).into_iter().map(|a| (t, a)));
        t += step;
    }
    out
}

/// Like [`run`], but the peer beacons every second and (if `alive`) sends
/// authenticated packets every 100 ms.
fn run_with_peer(
    link: &mut Link,
    from: u64,
    to: u64,
    peer_addr: SocketAddr,
    alive: bool,
) -> Vec<(u64, Action)> {
    let mut out = Vec::new();
    for t in (from..to).step_by(10) {
        if t % 1000 == 0 {
            link.on_beacon(ms(t), peer_addr, &beacon(PEER, false));
        }
        if alive && t % 100 == 0 {
            link.on_packet_from_peer(ms(t), peer_addr);
        }
        out.extend(link.poll(ms(t)).into_iter().map(|a| (t, a)));
    }
    out
}

fn without_beacons(actions: &[(u64, Action)]) -> Vec<(u64, Action)> {
    actions
        .iter()
        .filter(|(_, a)| !matches!(a, Action::SendBeacon(_)))
        .copied()
        .collect()
}

fn handshakes(actions: &[(u64, Action)]) -> Vec<(u64, SocketAddr, u32)> {
    actions
        .iter()
        .filter_map(|(t, a)| match *a {
            Action::StartHandshake { addr, attempt, .. } => Some((*t, addr, attempt)),
            _ => None,
        })
        .collect()
}

/// Gets `link` connected to PEER at `peer_addr` at time `t`.
fn connect(link: &mut Link, t: u64, peer_addr: SocketAddr) {
    link.on_beacon(ms(t), peer_addr, &beacon(PEER, false));
    link.poll(ms(t));
    link.on_session_established(ms(t), PEER, peer_addr);
    link.poll(ms(t));
    assert_eq!(link.status(), LinkStatus::Connected);
}

// ----- beacons ----------------------------------------------------------

#[test]
fn beacons_every_second_from_the_start() {
    let mut l = paired_link();
    let acts = run(&mut l, 0, 3_500, 10);
    let times: Vec<u64> = acts.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, [0, 1000, 2000, 3000]);
    assert_eq!(acts[0].1, Action::SendBeacon(beacon(ME, false)));
    assert_eq!(l.status(), LinkStatus::Searching);
}

#[test]
fn own_beacons_are_ignored() {
    let mut l = paired_link();
    l.add_paired(ME); // even if (wrongly) paired with ourselves
    for t in (0..12_000).step_by(1000) {
        l.on_beacon(ms(t), addr(1), &beacon(ME, true));
    }
    let acts = without_beacons(&run(&mut l, 0, 12_000, 10));
    // Our looped-back broadcast is no proof that the firewall lets packets in.
    assert_eq!(acts, [(10_000, Action::ShowFirewallHint)]);
}

// ----- connecting -------------------------------------------------------

#[test]
fn paired_peer_is_connected_as_initiator() {
    let mut l = paired_link();
    l.poll(ms(0));
    l.on_beacon(ms(300), addr(2), &beacon(PEER, false));
    assert_eq!(
        l.poll(ms(300)),
        [
            Action::StartHandshake {
                peer: PEER,
                addr: addr(2),
                attempt: 1
            },
            Action::StatusChanged(LinkStatus::Connecting),
        ]
    );
    assert_eq!(l.peer(), Some(PEER));
    assert_eq!(l.peer_addr(), None);

    l.on_session_established(ms(400), PEER, addr(2));
    assert_eq!(
        l.poll(ms(400)),
        [
            Action::StatusChanged(LinkStatus::Connected),
            Action::SendKeepalive { to: addr(2) },
        ]
    );
    assert_eq!(l.peer_addr(), Some(addr(2)));

    // Keepalives every second while the peer stays alive; no handshakes.
    let acts = without_beacons(&run_with_peer(&mut l, 410, 5_000, addr(2), true));
    let keepalive_times: Vec<u64> = acts.iter().map(|(t, _)| *t).collect();
    assert_eq!(keepalive_times, [1400, 2400, 3400, 4400]);
    assert!(acts
        .iter()
        .all(|(_, a)| *a == Action::SendKeepalive { to: addr(2) }));
}

#[test]
fn beacon_port_is_used_for_the_peer_address() {
    let mut l = paired_link();
    let from = SocketAddr::from(([10, 0, 0, 7], 50_000)); // ephemeral source port
    let b = Beacon {
        port: 40_000,
        ..beacon(PEER, false)
    };
    l.on_beacon(ms(0), from, &b);
    assert!(l.poll(ms(0)).contains(&Action::StartHandshake {
        peer: PEER,
        addr: SocketAddr::from(([10, 0, 0, 7], 40_000)),
        attempt: 1
    }));
}

#[test]
fn higher_fingerprint_waits_for_the_handshake() {
    let mut l = Link::new(ms(0), PEER); // we are the higher one now
    l.add_paired(ME);
    l.on_beacon(ms(0), addr(1), &beacon(ME, false));
    assert_eq!(
        without_beacons(&run(&mut l, 0, 1, 1)),
        [
            (
                0,
                Action::ExpectHandshake {
                    peer: ME,
                    addr: addr(1)
                }
            ),
            (0, Action::StatusChanged(LinkStatus::Connecting)),
        ]
    );
    // Keeps waiting (never initiates) while the peer keeps beaconing.
    for t in (1..10_000).step_by(10) {
        if t % 1000 == 1 {
            l.on_beacon(ms(t), addr(1), &beacon(ME, false));
        }
        for a in l.poll(ms(t)) {
            assert!(matches!(a, Action::SendBeacon(_)), "unexpected {a:?}");
        }
    }
    assert_eq!(l.status(), LinkStatus::Connecting);
    // The peer's handshake arrives.
    l.on_session_established(ms(10_000), ME, addr(1));
    assert!(l
        .poll(ms(10_000))
        .contains(&Action::StatusChanged(LinkStatus::Connected)));
}

#[test]
fn tie_break_is_antisymmetric() {
    assert!(initiates_handshake(fp(1), fp(2)));
    assert!(!initiates_handshake(fp(2), fp(1)));
    assert!(!initiates_handshake(fp(3), fp(3)));
    // Compared as big-endian bytes: the first byte decides.
    let a = Fingerprint([0, 255, 255, 255, 255, 255, 255, 255]);
    let b = Fingerprint([1, 0, 0, 0, 0, 0, 0, 0]);
    assert!(initiates_handshake(a, b) && !initiates_handshake(b, a));
}

/// Two `Link`s talking through a simulated LAN. Handshakes complete
/// instantly when both ends are reachable.
struct Sim {
    links: [Link; 2],
    addrs: [SocketAddr; 2],
    network_up: bool,
    handshakes_started: [u32; 2],
    log: Vec<(u64, usize, Action)>,
}

impl Sim {
    fn new(fp_a: Fingerprint, fp_b: Fingerprint) -> Sim {
        let mut a = Link::new(ms(0), fp_a);
        let mut b = Link::new(ms(0), fp_b);
        a.add_paired(fp_b);
        b.add_paired(fp_a);
        Sim {
            links: [a, b],
            addrs: [addr(1), addr(2)],
            network_up: true,
            handshakes_started: [0; 2],
            log: Vec::new(),
        }
    }

    fn step(&mut self, t: u64) {
        for i in 0..2 {
            let other = 1 - i;
            for a in self.links[i].poll(ms(t)) {
                self.log.push((t, i, a));
                if !self.network_up {
                    continue;
                }
                match a {
                    Action::SendBeacon(b) => self.links[other].on_beacon(ms(t), self.addrs[i], &b),
                    Action::StartHandshake { peer, addr, .. } => {
                        self.handshakes_started[i] += 1;
                        if addr == self.addrs[other] {
                            let me = self.links[i].me();
                            self.links[i].on_session_established(ms(t), peer, addr);
                            self.links[other].on_session_established(ms(t), me, self.addrs[i]);
                        }
                    }
                    Action::SendKeepalive { to } if to == self.addrs[other] => {
                        self.links[other].on_packet_from_peer(ms(t), self.addrs[i]);
                    }
                    _ => {}
                }
            }
        }
    }

    fn run(&mut self, from: u64, to: u64) {
        for t in (from..to).step_by(10) {
            self.step(t);
        }
    }

    fn both(&self, s: LinkStatus) -> bool {
        self.links.iter().all(|l| l.status() == s)
    }
}

#[test]
fn two_links_connect_once_with_one_initiator() {
    // B has the lower fingerprint, so only B initiates.
    let mut sim = Sim::new(fp(200), fp(3));
    sim.run(0, 1_000);
    assert!(sim.both(LinkStatus::Connected), "connected within 1 s");
    sim.run(1_000, 60_000);
    assert!(sim.both(LinkStatus::Connected));
    assert_eq!(sim.handshakes_started, [0, 1]);
    assert!(!sim
        .log
        .iter()
        .any(|(_, _, a)| matches!(a, Action::PeerLost { .. } | Action::ShowFirewallHint)));
}

#[test]
fn two_links_recover_after_an_outage() {
    let mut sim = Sim::new(fp(3), fp(200));
    sim.run(0, 2_000);
    assert!(sim.both(LinkStatus::Connected));
    sim.network_up = false; // router reboot
    sim.run(2_000, 3_990);
    assert!(sim.both(LinkStatus::Connected), "3 s grace period");
    sim.run(3_990, 8_000);
    assert!(sim.both(LinkStatus::Searching));
    sim.network_up = true;
    sim.run(8_000, 10_000);
    assert!(sim.both(LinkStatus::Connected));
    assert_eq!(sim.handshakes_started, [2, 0]);
}

// ----- liveness -----------------------------------------------------------

#[test]
fn link_goes_down_after_3s_silence_and_rediscovers() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    run_with_peer(&mut l, 10, 5_000, addr(2), true);
    assert_eq!(l.status(), LinkStatus::Connected);
    // Last packet at 4900 ms; the peer PC then switches off (no beacons).
    let acts = without_beacons(&run(&mut l, 5_000, 9_000, 10));
    assert_eq!(
        acts,
        [
            (5_000, Action::SendKeepalive { to: addr(2) }),
            (6_000, Action::SendKeepalive { to: addr(2) }),
            (7_000, Action::SendKeepalive { to: addr(2) }),
            (
                7_900,
                Action::PeerLost {
                    peer: PEER,
                    reason: LostReason::Timeout
                }
            ),
            (7_900, Action::StatusChanged(LinkStatus::Searching)),
        ]
    );
    // Back to discovery: beacons go on, no keepalives, no handshakes.
    let acts = run(&mut l, 9_000, 20_000, 10);
    assert!(acts.iter().all(|(_, a)| matches!(a, Action::SendBeacon(_))));
    // The peer comes back.
    l.on_beacon(ms(20_000), addr(2), &beacon(PEER, false));
    assert!(l.poll(ms(20_000)).contains(&Action::StartHandshake {
        peer: PEER,
        addr: addr(2),
        attempt: 1
    }));
}

#[test]
fn beacons_alone_do_not_keep_a_session_alive() {
    // E.g. the peer program restarted: it still beacons, but our session
    // is dead. After 3 s we reconnect right away.
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    let acts = without_beacons(&run_with_peer(&mut l, 0, 4_000, addr(2), false));
    let lost = acts
        .iter()
        .position(|(_, a)| matches!(a, Action::PeerLost { .. }))
        .expect("session must time out");
    assert_eq!(acts[lost].0, 3_000);
    assert_eq!(
        acts[lost + 1..]
            .iter()
            .take(3)
            .map(|(_, a)| *a)
            .collect::<Vec<_>>(),
        [
            Action::StatusChanged(LinkStatus::Searching),
            Action::StartHandshake {
                peer: PEER,
                addr: addr(2),
                attempt: 1
            },
            Action::StatusChanged(LinkStatus::Connecting),
        ]
    );
}

// ----- address changes ----------------------------------------------------

#[test]
fn authenticated_packet_from_new_address_moves_the_session() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    l.on_packet_from_peer(ms(500), addr(3)); // DHCP gave the peer a new IP
    assert_eq!(
        l.poll(ms(500)),
        [Action::PeerAddressChanged {
            peer: PEER,
            old: addr(2),
            new: addr(3)
        }]
    );
    assert_eq!(l.peer_addr(), Some(addr(3)));
    let acts = without_beacons(&run(&mut l, 510, 1_100, 10));
    assert_eq!(acts, [(1_000, Action::SendKeepalive { to: addr(3) })]);
}

#[test]
fn beacon_from_new_address_only_probes_a_live_session() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    // A beacon (forgeable!) claims the peer is now at .3.
    let mut acts = Vec::new();
    for t in (0..6_000).step_by(10) {
        if t % 1000 == 500 {
            l.on_beacon(ms(t), addr(3), &beacon(PEER, false));
        }
        if t % 100 == 0 {
            l.on_packet_from_peer(ms(t), addr(2)); // old session still alive
        }
        acts.extend(l.poll(ms(t)).into_iter().map(|a| (t, a)));
    }
    // The session stays where it is...
    assert_eq!(l.peer_addr(), Some(addr(2)));
    assert!(!acts.iter().any(|(_, a)| matches!(
        a,
        Action::PeerAddressChanged { .. } | Action::PeerLost { .. }
    )));
    // ...but a rate-limited probe handshake goes to the new address
    // (first allowed 2 s after connecting, then every 2 s).
    assert_eq!(
        handshakes(&acts),
        [(2_500, addr(3), 1), (4_500, addr(3), 1)]
    );
    // The probe succeeds: now the session moves.
    l.on_session_established(ms(6_000), PEER, addr(3));
    assert_eq!(
        l.poll(ms(5_995)),
        [
            Action::PeerAddressChanged {
                peer: PEER,
                old: addr(2),
                new: addr(3)
            },
            Action::SendKeepalive { to: addr(3) },
        ]
    );
}

/// Both PCs on two networks (say a direct cable and the normal LAN): beacons
/// arrive from both addresses. The session must stay put, and move only when
/// the first network goes away.
#[test]
fn a_second_network_does_not_disturb_the_session() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    let mut acts = Vec::new();
    for t in (0..20_000).step_by(10) {
        if t % 1000 == 0 && t < 10_000 {
            l.on_beacon(ms(t), addr(2), &beacon(PEER, false));
        }
        if t % 1000 == 20 {
            l.on_beacon(ms(t), addr(3), &beacon(PEER, false));
        }
        if t % 100 == 0 {
            l.on_packet_from_peer(ms(t), addr(2));
        }
        acts.extend(l.poll(ms(t)).into_iter().map(|a| (t, a)));
    }
    let tries = handshakes(&acts);
    assert!(
        tries.iter().all(|(t, ..)| *t >= 10_000),
        "probed a healthy session: {tries:?}"
    );
    // Last beacon from .2 at 9 s: tried at .3 within 2 s of it.
    assert_eq!(
        tries.first().map(|(t, a, _)| (*t, *a)),
        Some((11_020, addr(3)))
    );
}

#[test]
fn responder_does_not_probe() {
    let mut l = Link::new(ms(0), PEER);
    l.add_paired(ME);
    l.on_session_established(ms(0), ME, addr(1));
    for t in (0..6_000).step_by(10) {
        if t % 1000 == 0 {
            l.on_beacon(ms(t), addr(5), &beacon(ME, false));
        }
        if t % 100 == 0 {
            l.on_packet_from_peer(ms(t), addr(1));
        }
        for a in l.poll(ms(t)) {
            assert!(!matches!(a, Action::StartHandshake { .. }));
        }
    }
}

#[test]
fn peer_moving_during_handshake_restarts_it_there() {
    let mut l = paired_link();
    l.on_beacon(ms(0), addr(2), &beacon(PEER, false));
    l.poll(ms(0));
    l.on_beacon(ms(500), addr(3), &beacon(PEER, false));
    assert_eq!(
        l.poll(ms(500)),
        [Action::StartHandshake {
            peer: PEER,
            addr: addr(3),
            attempt: 1
        }]
    );
    assert_eq!(l.status(), LinkStatus::Connecting);
}

// ----- handshake retries ------------------------------------------------

#[test]
fn handshake_retries_with_backoff() {
    let mut l = paired_link();
    // The peer keeps beaconing but never completes a handshake.
    let acts = run_with_peer(&mut l, 0, 25_000, addr(2), false);
    let times: Vec<u64> = handshakes(&acts).iter().map(|h| h.0).collect();
    // timeout 1 s, then pause 0.25, 0.5, 1, 2, 4, 4, ... s
    assert_eq!(
        times,
        [0, 1_250, 2_750, 4_750, 7_750, 12_750, 17_750, 22_750]
    );
    let attempts: Vec<u32> = handshakes(&acts).iter().map(|h| h.2).collect();
    assert_eq!(attempts, (1..=8).collect::<Vec<_>>());
    assert_eq!(l.status(), LinkStatus::Connecting);
}

#[test]
fn reported_handshake_failure_retries_sooner() {
    let mut l = paired_link();
    l.on_beacon(ms(0), addr(2), &beacon(PEER, false));
    l.poll(ms(0));
    l.on_handshake_failed(ms(100));
    let acts = run_with_peer(&mut l, 100, 2_000, addr(2), false);
    assert_eq!(handshakes(&acts), [(350, addr(2), 2), (1_850, addr(2), 3)]);
    // Failure reports in other states are harmless.
    l.on_session_established(ms(2_000), PEER, addr(2));
    l.on_handshake_failed(ms(2_000));
    l.poll(ms(2_000));
    assert_eq!(l.status(), LinkStatus::Connected);
}

#[test]
fn handshake_gives_up_when_peer_stops_beaconing() {
    let mut l = paired_link();
    l.on_beacon(ms(0), addr(2), &beacon(PEER, false));
    let acts = without_beacons(&run(&mut l, 0, 10_000, 10));
    assert_eq!(
        acts,
        [
            (
                0,
                Action::StartHandshake {
                    peer: PEER,
                    addr: addr(2),
                    attempt: 1
                }
            ),
            (0, Action::StatusChanged(LinkStatus::Connecting)),
            (
                1_250,
                Action::StartHandshake {
                    peer: PEER,
                    addr: addr(2),
                    attempt: 2
                }
            ),
            (
                2_750,
                Action::StartHandshake {
                    peer: PEER,
                    addr: addr(2),
                    attempt: 3
                }
            ),
            (
                3_000,
                Action::PeerLost {
                    peer: PEER,
                    reason: LostReason::Timeout
                }
            ),
            (3_000, Action::StatusChanged(LinkStatus::Searching)),
        ]
    );
}

#[test]
fn responder_gives_up_when_peer_stops_beaconing() {
    let mut l = Link::new(ms(0), PEER);
    l.add_paired(ME);
    l.on_beacon(ms(0), addr(1), &beacon(ME, false));
    let acts = without_beacons(&run(&mut l, 0, 5_000, 10));
    assert_eq!(
        acts[2..],
        [
            (
                3_000,
                Action::PeerLost {
                    peer: ME,
                    reason: LostReason::Timeout
                }
            ),
            (3_000, Action::StatusChanged(LinkStatus::Searching)),
        ]
    );
}

// ----- pairing ------------------------------------------------------------

#[test]
fn unpaired_peers_are_ignored_outside_the_pairing_window() {
    let mut l = paired_link();
    for t in (0..30_000).step_by(10) {
        if t % 1000 == 0 {
            // Third PCs, some even in pairing mode themselves.
            l.on_beacon(ms(t), addr(5), &beacon(fp(5), true));
            l.on_beacon(ms(t), addr(6), &beacon(fp(6), false));
        }
        for a in l.poll(ms(t)) {
            assert!(matches!(a, Action::SendBeacon(_)), "unexpected {a:?}");
        }
    }
    assert_eq!(l.status(), LinkStatus::Searching);
}

#[test]
fn pairing_window_reports_candidates_and_expires_after_60s() {
    let mut l = paired_link();
    l.poll(ms(0));
    l.open_pairing_window(ms(200));
    assert!(l.pairing_window_open(ms(200)));
    // Our beacon advertises pairing mode right away.
    assert_eq!(l.poll(ms(200)), [Action::SendBeacon(beacon(ME, true))]);

    let mut acts = Vec::new();
    for t in (210..70_000).step_by(10) {
        if t % 1000 == 0 {
            l.on_beacon(ms(t), addr(5), &beacon(fp(5), true)); // candidate
            l.on_beacon(ms(t), addr(6), &beacon(fp(6), false)); // not pairing
        }
        if t == 30_000 {
            l.on_beacon(ms(t), addr(7), &beacon(fp(7), true)); // second candidate
        }
        acts.extend(l.poll(ms(t)).into_iter().map(|a| (t, a)));
    }
    assert_eq!(
        without_beacons(&acts),
        [
            (
                1_000,
                Action::PairingCandidate {
                    fingerprint: fp(5),
                    addr: addr(5)
                }
            ),
            (
                30_000,
                Action::PairingCandidate {
                    fingerprint: fp(7),
                    addr: addr(7)
                }
            ),
            (60_200, Action::PairingWindowClosed),
        ]
    );
    // Flag in our beacons follows the window.
    for (t, a) in &acts {
        if let Action::SendBeacon(b) = a {
            assert_eq!(b.pairing_open, *t < 60_200, "at {t}");
        }
    }
    assert!(!l.pairing_window_open(ms(60_200)));
    assert_eq!(l.status(), LinkStatus::Searching, "never auto-connects");
}

#[test]
fn pairing_candidates_are_capped_and_window_can_be_closed() {
    let mut l = paired_link();
    l.open_pairing_window(ms(0));
    for n in 10..100 {
        l.on_beacon(ms(0), addr(n), &beacon(fp(n), true));
    }
    let candidates = l
        .poll(ms(0))
        .iter()
        .filter(|a| matches!(a, Action::PairingCandidate { .. }))
        .count();
    assert_eq!(candidates, MAX_CANDIDATES);
    l.close_pairing_window();
    assert_eq!(l.poll(ms(10)), [Action::PairingWindowClosed]);
    l.close_pairing_window(); // second close is a no-op
    assert_eq!(l.poll(ms(20)), []);
}

#[test]
fn new_pairing_lets_the_peer_connect() {
    let mut l = Link::new(ms(0), ME);
    l.open_pairing_window(ms(0));
    l.on_beacon(ms(0), addr(2), &beacon(PEER, true));
    assert!(l.poll(ms(0)).contains(&Action::PairingCandidate {
        fingerprint: PEER,
        addr: addr(2)
    }));
    // Unpaired: an established session is refused.
    l.on_session_established(ms(10), PEER, addr(2));
    l.poll(ms(10));
    assert_eq!(l.status(), LinkStatus::Searching);
    // The XX pairing completes and the user confirms the code.
    l.add_paired(PEER);
    l.close_pairing_window();
    l.on_beacon(ms(1_000), addr(2), &beacon(PEER, false));
    assert!(l.poll(ms(1_000)).contains(&Action::StartHandshake {
        peer: PEER,
        addr: addr(2),
        attempt: 1
    }));
}

#[test]
fn unpairing_drops_the_connection() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    l.remove_paired(PEER);
    assert_eq!(
        l.poll(ms(10)),
        [
            Action::PeerLost {
                peer: PEER,
                reason: LostReason::Unpaired
            },
            Action::StatusChanged(LinkStatus::Searching),
        ]
    );
    // Its beacons are now ignored.
    l.on_beacon(ms(20), addr(2), &beacon(PEER, false));
    assert_eq!(l.poll(ms(20)), []);
    assert!(!l.is_paired(PEER));
    l.set_paired(&[PEER]);
    assert!(l.is_paired(PEER));
}

#[test]
fn spoofed_beacon_flood_causes_no_actions() {
    let mut l = paired_link();
    for t in 0..2_000u64 {
        let n = (t % 250) as u8;
        let f = Fingerprint([n, (t >> 8) as u8, 7, 7, 7, 7, 7, 7]);
        l.on_beacon(ms(t), addr(n), &beacon(f, true));
        for a in l.poll(ms(t)) {
            assert!(matches!(a, Action::SendBeacon(_)), "unexpected {a:?}");
        }
        assert!(l.sightings.len() <= MAX_SIGHTINGS);
    }
    // The real peer still gets through.
    l.on_beacon(ms(2_000), addr(2), &beacon(PEER, false));
    assert!(l
        .poll(ms(2_000))
        .contains(&Action::StatusChanged(LinkStatus::Connecting)));
}

// ----- firewall hint (D17) --------------------------------------------------

#[test]
fn firewall_hint_after_10s_of_silence_and_cleared_by_a_beacon() {
    let mut l = paired_link();
    let acts = without_beacons(&run(&mut l, 0, 15_000, 10));
    assert_eq!(acts, [(10_000, Action::ShowFirewallHint)]);
    assert!(l.firewall_hint_visible());

    // Any beacon (even an unpaired one) proves packets get in.
    l.on_beacon(ms(14_995), addr(5), &beacon(fp(5), false));
    assert_eq!(l.poll(ms(14_995)), [Action::ClearFirewallHint]);
    assert!(!l.firewall_hint_visible());

    // The other PC switching off later is not a firewall problem.
    let acts = without_beacons(&run(&mut l, 15_010, 60_000, 10));
    assert_eq!(acts, []);
}

#[test]
fn no_firewall_hint_when_something_arrived_in_time() {
    let mut l = paired_link();
    l.on_beacon(ms(9_990), addr(6), &beacon(fp(6), false));
    let acts = without_beacons(&run(&mut l, 0, 30_000, 10));
    assert_eq!(acts, []);
}

// ----- network change (sleep / resume / new IP) ----------------------------

#[test]
fn network_change_drops_session_and_reconnects_promptly() {
    let mut l = paired_link();
    connect(&mut l, 0, addr(2));
    run_with_peer(&mut l, 10, 5_000, addr(2), true);

    l.on_network_change(ms(5_000));
    assert_eq!(
        l.poll(ms(5_000)),
        [
            Action::RebindSocket,
            Action::PeerLost {
                peer: PEER,
                reason: LostReason::NetworkChange
            },
            Action::StatusChanged(LinkStatus::Searching),
            Action::SendBeacon(beacon(ME, false)),
        ]
    );
    // Old address knowledge is gone: nothing happens until a fresh beacon.
    assert_eq!(run(&mut l, 5_010, 5_500, 10), []);
    // The peer's next beacon (it saw ours) reconnects immediately.
    l.on_beacon(ms(5_600), addr(4), &beacon(PEER, false));
    assert_eq!(
        l.poll(ms(5_600)),
        [
            Action::StartHandshake {
                peer: PEER,
                addr: addr(4),
                attempt: 1
            },
            Action::StatusChanged(LinkStatus::Connecting),
        ]
    );
}

#[test]
fn network_change_rearms_the_firewall_hint() {
    let mut l = paired_link();
    l.on_beacon(ms(0), addr(5), &beacon(fp(5), false));
    run(&mut l, 0, 20_000, 10);
    l.on_network_change(ms(20_000)); // e.g. now on a "Public" network
    let acts = without_beacons(&run(&mut l, 20_000, 40_000, 10));
    assert_eq!(
        acts,
        [
            (20_000, Action::RebindSocket),
            (30_000, Action::ShowFirewallHint)
        ]
    );
}

#[test]
fn network_change_while_searching_only_rebinds() {
    let mut l = paired_link();
    l.poll(ms(0));
    l.on_network_change(ms(300));
    assert_eq!(
        l.poll(ms(300)),
        [Action::RebindSocket, Action::SendBeacon(beacon(ME, false))]
    );
}

// ----- next_deadline --------------------------------------------------------

#[derive(Clone, Copy)]
enum Ev {
    Beacon(Fingerprint, SocketAddr, bool),
    Packet(SocketAddr),
    Established(SocketAddr),
    HsFailed,
    NetChange,
    OpenPairing,
}

fn scenario() -> Vec<(u64, Ev)> {
    let mut ev = Vec::new();
    for t in (12_000..40_000).step_by(1000) {
        ev.push((t, Ev::Beacon(PEER, addr(2), false)));
    }
    ev.push((14_600, Ev::HsFailed));
    ev.push((16_000, Ev::Established(addr(2))));
    for t in (16_000..25_000).step_by(500) {
        ev.push((t, Ev::Packet(addr(2))));
    }
    ev.push((21_234, Ev::Packet(addr(3))));
    ev.push((30_000, Ev::NetChange));
    ev.push((31_000, Ev::OpenPairing));
    ev.push((32_000, Ev::Beacon(fp(5), addr(5), true)));
    ev.push((33_000, Ev::Beacon(fp(5), addr(5), true)));
    ev.sort_by_key(|e| e.0);
    ev
}

fn apply(l: &mut Link, t: u64, ev: Ev) {
    match ev {
        Ev::Beacon(f, a, p) => l.on_beacon(ms(t), a, &beacon(f, p)),
        Ev::Packet(a) => l.on_packet_from_peer(ms(t), a),
        Ev::Established(a) => l.on_session_established(ms(t), PEER, a),
        Ev::HsFailed => l.on_handshake_failed(ms(t)),
        Ev::NetChange => l.on_network_change(ms(t)),
        Ev::OpenPairing => l.open_pairing_window(ms(t)),
    }
}

#[test]
fn polling_only_at_deadlines_gives_the_same_result() {
    const END: u64 = 100_000;
    let events = scenario();

    // Reference: poll every millisecond.
    let mut l = paired_link();
    let mut reference = Vec::new();
    let mut i = 0;
    for t in 0..END {
        while i < events.len() && events[i].0 == t {
            apply(&mut l, t, events[i].1);
            i += 1;
        }
        reference.extend(l.poll(ms(t)).into_iter().map(|a| (t, a)));
    }

    // Event-driven: poll only after events and at next_deadline().
    let mut l = paired_link();
    let mut lazy = Vec::new();
    let mut i = 0;
    let mut t = 0;
    let mut polls = 0;
    while t < END {
        while i < events.len() && events[i].0 == t {
            apply(&mut l, t, events[i].1);
            i += 1;
        }
        lazy.extend(l.poll(ms(t)).into_iter().map(|a| (t, a)));
        polls += 1;
        let deadline = l.next_deadline().as_millis() as u64;
        assert!(deadline > t, "deadline {deadline} not after poll at {t}");
        let next_event = events.get(i).map_or(END, |e| e.0);
        t = deadline.min(next_event);
    }

    assert_eq!(lazy, reference);
    assert!(polls < 1_000, "{polls} polls: deadlines are too eager");
    // Sanity: the scenario exercised the interesting paths.
    let has = |f: &dyn Fn(&Action) -> bool| reference.iter().any(|(_, a)| f(a));
    assert!(has(&|a| *a == Action::ShowFirewallHint));
    assert!(has(&|a| matches!(a, Action::PeerAddressChanged { .. })));
    assert!(has(&|a| matches!(
        a,
        Action::PeerLost {
            reason: LostReason::Timeout,
            ..
        }
    )));
    assert!(has(&|a| *a == Action::PairingWindowClosed));
    assert!(has(&|a| matches!(a, Action::PairingCandidate { .. })));
}
