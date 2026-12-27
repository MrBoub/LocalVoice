//! Link management (milestone M3): discovery, connection set-up, liveness,
//! pairing visibility, firewall hint and recovery after sleep / IP changes.
//!
//! # Design: a pure state machine
//!
//! [`Link`] owns no sockets, threads or clocks. The caller (the network
//! thread) feeds it events and asks it what to do:
//!
//! ```text
//!   received valid beacon        ──► on_beacon(now, from, &beacon)
//!   authenticated packet arrived ──► on_packet_from_peer(now, from)
//!   KK handshake completed       ──► on_session_established(now, peer, addr)
//!   KK handshake failed          ──► on_handshake_failed(now)
//!   resume from sleep / new IP   ──► on_network_change(now)
//!   user clicked "Koppelen…"     ──► open_pairing_window(now)
//!
//!   regularly (at least at next_deadline())  ──► poll(now) -> Vec<Action>
//! ```
//!
//! Time is injected as a [`Time`] (a `Duration` since any fixed start
//! point, e.g. `start.elapsed()`), so the tests can simulate minutes of
//! traffic deterministically and without sleeping.
//!
//! # Rules implemented (spec "Netwerk", "Firewall", "Edge Cases", D6/D17/D18)
//!
//! * A beacon is broadcast every 1 s, always (also while connected, so a
//!   restarted peer or a pairing partner can find us).
//! * Only a peer whose fingerprint is in the paired set leads to a
//!   connection. Others are ignored, except while *our* 60 s pairing window
//!   is open *and* their beacon says their pairing window is open too: then
//!   they are reported as [`Action::PairingCandidate`] (never auto-picked).
//! * Exactly one side starts the session handshake: the one with the lower
//!   fingerprint (see [`initiates_handshake`]). It retries with backoff if
//!   a handshake does not complete within 1 s.
//! * While connected a keepalive goes out every 1 s; after 3 s without any
//!   authenticated packet the link is down and discovery takes over again.
//! * The session belongs to the peer's *key*, not its IP: an authenticated
//!   packet from a new address moves the session there
//!   ([`Action::PeerAddressChanged`]).
//! * If no beacon from another PC arrives within 10 s of start-up (or of a
//!   network change), [`Action::ShowFirewallHint`] is emitted (D17); the
//!   first beacon clears it again.
//!
//! Beacons are unauthenticated and can be forged by anyone on the LAN, so
//! they are only ever used as *hints* (where to try a handshake). They never
//! keep a session alive and never move a live session to another address.

mod pacer;
#[cfg(test)]
mod tests;

pub use pacer::Pacer;

use std::net::SocketAddr;
use std::time::Duration;

use crate::protocol::{Beacon, Fingerprint, PORT};

/// Point in time as seen by the caller: elapsed time since any fixed start
/// point (e.g. `Instant::elapsed()` of an `Instant` taken at start-up).
/// Must never go backwards.
pub type Time = Duration;

/// Tunable timings. [`LinkConfig::default`] holds the values from the spec.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// How often a discovery beacon is broadcast (spec: 1 s).
    pub beacon_interval: Duration,
    /// How often a keepalive goes to the connected peer (spec: 1 s).
    pub keepalive_interval: Duration,
    /// Silence after which a live session counts as dead (spec: 3 s).
    pub link_timeout: Duration,
    /// How long a peer's beacon is remembered. A peer that stops beaconing
    /// for this long is considered gone (also 3 s: three missed beacons).
    pub beacon_timeout: Duration,
    /// How long a handshake attempt may take before it counts as failed.
    pub handshake_timeout: Duration,
    /// Pause before the first retry; doubles per failed attempt...
    pub handshake_retry_base: Duration,
    /// ...up to this maximum.
    pub handshake_retry_max: Duration,
    /// Minimum time between "probe" handshakes towards a new address of a
    /// peer we are still connected to (see [`Link::on_beacon`]).
    pub probe_interval: Duration,
    /// How long the "Koppelen…" window stays open (spec: 60 s).
    pub pairing_window: Duration,
    /// Time without any beacon before the firewall hint appears (D17: 10 s).
    pub firewall_hint_after: Duration,
}

impl Default for LinkConfig {
    fn default() -> Self {
        LinkConfig {
            beacon_interval: Duration::from_secs(1),
            keepalive_interval: Duration::from_secs(1),
            link_timeout: Duration::from_secs(3),
            beacon_timeout: Duration::from_secs(3),
            handshake_timeout: Duration::from_secs(1),
            handshake_retry_base: Duration::from_millis(250),
            handshake_retry_max: Duration::from_secs(4),
            probe_interval: Duration::from_secs(2),
            pairing_window: Duration::from_secs(60),
            firewall_hint_after: Duration::from_secs(10),
        }
    }
}

/// Coarse connection state, e.g. for the tray icon colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    /// No paired peer in sight (grey icon). Discovery is running.
    Searching,
    /// A paired peer is visible and a session handshake is being set up.
    Connecting,
    /// A session is up and the peer is alive.
    Connected,
}

/// Why a peer was lost (see [`Action::PeerLost`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostReason {
    /// No authenticated packet for `link_timeout`, or (while connecting)
    /// no beacon for `beacon_timeout`.
    Timeout,
    /// [`Link::on_network_change`] was called: our own network changed.
    NetworkChange,
    /// The peer was removed from the paired set.
    Unpaired,
    /// A session with another paired key took its place (only possible
    /// with more than one paired fingerprint).
    Replaced,
}

/// Something the caller must do. Returned by [`Link::poll`] in the order
/// they should be carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Broadcast this beacon now (to 255.255.255.255 and the broadcast
    /// address of every network of this PC, on [`PORT`]).
    SendBeacon(Beacon),
    /// Send an (encrypted) keepalive to the connected peer.
    SendKeepalive { to: SocketAddr },
    /// We are the initiator: start a Noise KK handshake with `peer` at
    /// `addr`. `attempt` counts from 1 and is for logging only. Report the
    /// outcome with [`Link::on_session_established`] or
    /// [`Link::on_handshake_failed`]. Starting a new attempt abandons any
    /// previous unfinished one.
    ///
    /// Can also arrive while [`LinkStatus::Connected`] (a "probe" towards a
    /// new address of the peer): keep the current session running until the
    /// new handshake completes.
    StartHandshake {
        peer: Fingerprint,
        addr: SocketAddr,
        attempt: u32,
    },
    /// We are the responder: `peer` (at `addr`) will start the handshake.
    /// Purely informative; the crypto layer should accept a KK handshake
    /// from any paired key and report success with
    /// [`Link::on_session_established`].
    ExpectHandshake { peer: Fingerprint, addr: SocketAddr },
    /// The session (or the handshake in progress) with `peer` is gone:
    /// drop its keys/state and stop sending audio.
    PeerLost {
        peer: Fingerprint,
        reason: LostReason,
    },
    /// The live session's peer now sends from `new`: send audio and
    /// keepalives there from now on.
    PeerAddressChanged {
        peer: Fingerprint,
        old: SocketAddr,
        new: SocketAddr,
    },
    /// During our pairing window an unpaired PC with its own pairing window
    /// open was seen. Show it to the user; do not pick one automatically.
    /// Reported once per fingerprint and address per window.
    PairingCandidate {
        fingerprint: Fingerprint,
        addr: SocketAddr,
    },
    /// The pairing window closed (expired or [`Link::close_pairing_window`]).
    PairingWindowClosed,
    /// Nothing heard for 10 s: show "Andere pc niet gevonden — mogelijk
    /// blokkeert de firewall LocalVoice" with the fix button (D17).
    ShowFirewallHint,
    /// A beacon arrived after all: hide the firewall hint.
    ClearFirewallHint,
    /// Our network changed: re-bind the UDP socket(s) before sending.
    /// Emitted once per [`Link::on_network_change`], before the new beacon.
    RebindSocket,
    /// [`Link::status`] changed (update the tray icon).
    StatusChanged(LinkStatus),
}

/// The deterministic tie-break: when both PCs see each other, only the one
/// with the lower fingerprint starts the session handshake. Without it both
/// sides would start a KK handshake at the same moment and the two
/// half-finished handshakes would cross.
pub fn initiates_handshake(me: Fingerprint, peer: Fingerprint) -> bool {
    me < peer
}

/// A PC whose beacon was seen recently.
#[derive(Debug, Clone, Copy)]
struct Sighting {
    fingerprint: Fingerprint,
    /// Source IP of the beacon + the port the beacon announces.
    addr: SocketAddr,
    last_seen: Time,
}

/// Progress of the initiator's current handshake attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// Handshake sent; fails if not completed by `timeout_at`.
    InFlight { timeout_at: Time },
    /// Previous attempt failed; next one starts at `retry_at`.
    Backoff { retry_at: Time },
}

/// Detailed connection state (what [`LinkStatus`] summarises).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conn {
    Searching,
    /// We start the handshake (lower fingerprint).
    Initiating {
        peer: Fingerprint,
        addr: SocketAddr,
        attempt: u32,
        phase: Attempt,
    },
    /// The peer starts the handshake; we wait for it.
    Awaiting {
        peer: Fingerprint,
        addr: SocketAddr,
    },
    Connected {
        peer: Fingerprint,
        addr: SocketAddr,
        last_rx: Time,
        /// Earliest time a new probe handshake may be started.
        next_probe: Time,
        /// Last beacon of the peer from `addr` itself.
        beacon_here: Time,
    },
}

impl Conn {
    fn status(&self) -> LinkStatus {
        match self {
            Conn::Searching => LinkStatus::Searching,
            Conn::Initiating { .. } | Conn::Awaiting { .. } => LinkStatus::Connecting,
            Conn::Connected { .. } => LinkStatus::Connected,
        }
    }

    fn peer(&self) -> Option<Fingerprint> {
        match *self {
            Conn::Searching => None,
            Conn::Initiating { peer, .. }
            | Conn::Awaiting { peer, .. }
            | Conn::Connected { peer, .. } => Some(peer),
        }
    }
}

/// Remembered sightings are capped so a flood of fake beacons with random
/// fingerprints cannot make us use unbounded memory.
const MAX_SIGHTINGS: usize = 16;
/// Most pairing candidates reported per pairing window (anti-spam).
const MAX_CANDIDATES: usize = 8;

/// The link state machine. See the module docs for how to drive it.
#[derive(Debug)]
pub struct Link {
    cfg: LinkConfig,
    me: Fingerprint,
    /// Port announced in our beacons.
    port: u16,
    paired: Vec<Fingerprint>,
    conn: Conn,
    sightings: Vec<Sighting>,
    beacon_pacer: Pacer,
    keepalive_pacer: Pacer,
    /// End of the pairing window, if open.
    pairing_until: Option<Time>,
    /// Candidates already reported in the current pairing window.
    candidates: Vec<(Fingerprint, SocketAddr)>,
    /// Start of the current "have we heard anything?" period (D17).
    silence_since: Time,
    /// Something from another PC arrived since `silence_since`.
    heard: bool,
    hint_visible: bool,
    /// Actions produced by `on_*` calls, handed out by the next `poll`.
    queue: Vec<Action>,
}

impl Link {
    /// A link for the identity `me` with the default timings and the
    /// standard [`PORT`]. `now` starts the 10 s firewall-hint clock.
    pub fn new(now: Time, me: Fingerprint) -> Self {
        Self::with_config(now, me, PORT, LinkConfig::default())
    }

    /// Like [`Link::new`] with a custom announced port and timings.
    pub fn with_config(now: Time, me: Fingerprint, port: u16, cfg: LinkConfig) -> Self {
        Link {
            beacon_pacer: Pacer::new(cfg.beacon_interval),
            keepalive_pacer: Pacer::new(cfg.keepalive_interval),
            cfg,
            me,
            port,
            paired: Vec::new(),
            conn: Conn::Searching,
            sightings: Vec::new(),
            pairing_until: None,
            candidates: Vec::new(),
            silence_since: now,
            heard: false,
            hint_visible: false,
            queue: Vec::new(),
        }
    }

    // ----- queries ---------------------------------------------------------

    /// Our own fingerprint.
    pub fn me(&self) -> Fingerprint {
        self.me
    }

    pub fn status(&self) -> LinkStatus {
        self.conn.status()
    }

    /// The peer we are connected or connecting to.
    pub fn peer(&self) -> Option<Fingerprint> {
        self.conn.peer()
    }

    /// Address of the live session's peer (only while connected).
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        match self.conn {
            Conn::Connected { addr, .. } => Some(addr),
            _ => None,
        }
    }

    pub fn is_paired(&self, fp: Fingerprint) -> bool {
        self.paired.contains(&fp)
    }

    pub fn pairing_window_open(&self, now: Time) -> bool {
        self.pairing_until.is_some_and(|until| now < until)
    }

    pub fn firewall_hint_visible(&self) -> bool {
        self.hint_visible
    }

    /// The beacon we currently broadcast.
    pub fn beacon(&self, now: Time) -> Beacon {
        Beacon {
            fingerprint: self.me,
            pairing_open: self.pairing_window_open(now),
            port: self.port,
        }
    }

    /// The latest time at which [`poll`](Link::poll) must be called again
    /// (it may be called earlier and more often). `Duration::ZERO` or a time
    /// in the past means "now". Useful as a socket receive timeout:
    /// `deadline.saturating_sub(now)`, but clamp it to at least 1 ms, since
    /// a zero timeout means "block forever" on most socket APIs.
    pub fn next_deadline(&self) -> Time {
        if !self.queue.is_empty() {
            return Duration::ZERO;
        }
        let mut t = self.beacon_pacer.next_due();
        let mut consider = |d: Time| t = t.min(d);
        if let Some(until) = self.pairing_until {
            consider(until);
        }
        if !self.heard && !self.hint_visible {
            consider(self.silence_since + self.cfg.firewall_hint_after);
        }
        match self.conn {
            Conn::Searching => {
                if self.sightings.iter().any(|s| self.is_paired(s.fingerprint)) {
                    consider(Duration::ZERO);
                }
            }
            Conn::Initiating { peer, phase, .. } => {
                consider(self.sighting_expiry(peer));
                consider(match phase {
                    Attempt::InFlight { timeout_at } => timeout_at,
                    Attempt::Backoff { retry_at } => retry_at,
                });
            }
            Conn::Awaiting { peer, .. } => consider(self.sighting_expiry(peer)),
            Conn::Connected { last_rx, .. } => {
                consider(last_rx + self.cfg.link_timeout);
                consider(self.keepalive_pacer.next_due());
            }
        }
        t
    }

    // ----- configuration / user actions -------------------------------------

    /// Replaces the set of paired fingerprints (normally zero or one).
    /// A connection to a fingerprint that is no longer paired is dropped.
    pub fn set_paired(&mut self, paired: &[Fingerprint]) {
        self.paired = paired.to_vec();
        self.drop_if_unpaired();
    }

    /// Adds a fingerprint after a successful pairing. Its next beacon
    /// starts a session.
    pub fn add_paired(&mut self, fp: Fingerprint) {
        if !self.paired.contains(&fp) {
            self.paired.push(fp);
        }
    }

    /// Forgets a pairing ("Koppeling vergeten"); drops its connection.
    pub fn remove_paired(&mut self, fp: Fingerprint) {
        self.paired.retain(|p| *p != fp);
        self.drop_if_unpaired();
    }

    /// User clicked "Koppelen…": accept pairing candidates for the next
    /// 60 s and advertise the pairing flag. Calling it again restarts the
    /// window and reports already known candidates again.
    pub fn open_pairing_window(&mut self, now: Time) {
        self.pairing_until = Some(now + self.cfg.pairing_window);
        self.candidates.clear();
        // Tell others right away instead of at the next 1 s tick.
        self.beacon_pacer.fire_now();
    }

    /// Ends the pairing window early (user cancelled, or pairing is done).
    pub fn close_pairing_window(&mut self) {
        if self.pairing_until.take().is_some() {
            self.candidates.clear();
            self.queue.push(Action::PairingWindowClosed);
        }
    }

    // ----- events -----------------------------------------------------------

    /// A valid beacon (see [`Beacon::decode`]) arrived from `from`.
    ///
    /// The peer's address is taken as the beacon's source IP plus the port
    /// the beacon announces. Our own beacons (broadcasts are usually looped
    /// back to the sender) are ignored.
    pub fn on_beacon(&mut self, now: Time, from: SocketAddr, beacon: &Beacon) {
        let fp = beacon.fingerprint;
        if fp == self.me {
            return;
        }
        self.heard_something();
        let addr = SocketAddr::new(from.ip(), beacon.port);
        self.remember(now, fp, addr);

        if self.is_paired(fp) {
            self.paired_beacon(now, fp, addr);
        } else if beacon.pairing_open && self.pairing_window_open(now) {
            let key = (fp, addr);
            if !self.candidates.contains(&key) && self.candidates.len() < MAX_CANDIDATES {
                self.candidates.push(key);
                self.queue.push(Action::PairingCandidate {
                    fingerprint: fp,
                    addr,
                });
            }
        }
        // Any other unpaired PC: ignored on purpose (no actions, no spam).
    }

    /// An authenticated packet (audio, keepalive, control) of the current
    /// session arrived from `from`. This is what keeps the link alive.
    pub fn on_packet_from_peer(&mut self, now: Time, from: SocketAddr) {
        self.heard_something();
        if let Conn::Connected {
            peer,
            ref mut addr,
            ref mut last_rx,
            ..
        } = self.conn
        {
            *last_rx = now;
            if *addr != from {
                // Authenticated, so it really is the peer: follow it (DHCP).
                let old = std::mem::replace(addr, from);
                self.queue.push(Action::PeerAddressChanged {
                    peer,
                    old,
                    new: from,
                });
            }
        }
    }

    /// A Noise KK session with `peer` completed (as initiator or responder)
    /// and its packets come from `addr`. Ignored for unpaired keys.
    pub fn on_session_established(&mut self, now: Time, peer: Fingerprint, addr: SocketAddr) {
        if !self.is_paired(peer) {
            return;
        }
        self.heard_something();
        match self.conn {
            Conn::Connected {
                peer: old_peer,
                addr: old,
                ..
            } if old_peer == peer && old != addr => {
                self.queue.push(Action::PeerAddressChanged {
                    peer,
                    old,
                    new: addr,
                });
            }
            Conn::Connected { peer: old_peer, .. } if old_peer != peer => {
                self.queue.push(Action::PeerLost {
                    peer: old_peer,
                    reason: LostReason::Replaced,
                });
            }
            _ => {}
        }
        self.keepalive_pacer.fire_now();
        self.set_conn(Conn::Connected {
            peer,
            addr,
            last_rx: now,
            next_probe: now + self.cfg.probe_interval,
            beacon_here: now,
        });
    }

    /// The handshake we started failed (bad reply, peer refused, ...).
    /// Schedules the next attempt with backoff. Ignored unless we are
    /// initiating; a failed probe while connected changes nothing.
    pub fn on_handshake_failed(&mut self, now: Time) {
        if let Conn::Initiating {
            attempt,
            ref mut phase,
            ..
        } = self.conn
        {
            if let Attempt::InFlight { .. } = phase {
                *phase = Attempt::Backoff {
                    retry_at: now + retry_delay(&self.cfg, attempt),
                };
            }
        }
    }

    /// Our own network changed: resume from sleep or a new IP address.
    /// Drops any session (a fresh handshake follows), forgets all peer
    /// addresses, asks the caller to re-bind its socket and beacons at once
    /// so the peer finds us again within about a second (D18).
    pub fn on_network_change(&mut self, now: Time) {
        self.queue.push(Action::RebindSocket);
        if let Some(peer) = self.conn.peer() {
            self.queue.push(Action::PeerLost {
                peer,
                reason: LostReason::NetworkChange,
            });
        }
        self.set_conn(Conn::Searching);
        self.sightings.clear();
        self.candidates.clear();
        self.beacon_pacer.fire_now();
        // The new network may have another firewall profile: re-arm D17.
        self.silence_since = now;
        self.heard = false;
    }

    /// Runs the timers and returns everything the caller should do now:
    /// first the actions caused by `on_*` calls since the last poll, then
    /// timer-driven ones. Call it after each `on_*` call and no later than
    /// [`next_deadline`](Link::next_deadline).
    pub fn poll(&mut self, now: Time) -> Vec<Action> {
        // Pairing window expiry.
        if self.pairing_until.is_some_and(|until| now >= until) {
            self.close_pairing_window();
        }

        // Forget PCs that stopped beaconing.
        let ttl = self.cfg.beacon_timeout;
        self.sightings
            .retain(|s| now.saturating_sub(s.last_seen) < ttl);

        self.check_connection(now);

        // Searching and a paired peer is in sight: start connecting.
        if self.conn == Conn::Searching {
            let best = self
                .sightings
                .iter()
                .filter(|s| self.is_paired(s.fingerprint))
                .max_by_key(|s| s.last_seen)
                .copied();
            if let Some(s) = best {
                self.begin(now, s.fingerprint, s.addr);
            }
        }

        if self.beacon_pacer.poll(now) {
            let beacon = self.beacon(now);
            self.queue.push(Action::SendBeacon(beacon));
        }

        if let Conn::Connected { addr, .. } = self.conn {
            if self.keepalive_pacer.poll(now) {
                self.queue.push(Action::SendKeepalive { to: addr });
            }
        }

        // D17: nothing at all heard for 10 s -> probably the firewall.
        if !self.heard
            && !self.hint_visible
            && now.saturating_sub(self.silence_since) >= self.cfg.firewall_hint_after
        {
            self.hint_visible = true;
            self.queue.push(Action::ShowFirewallHint);
        }

        std::mem::take(&mut self.queue)
    }

    // ----- internals --------------------------------------------------------

    /// Records that another PC reached us (clears the firewall hint).
    fn heard_something(&mut self) {
        self.heard = true;
        if self.hint_visible {
            self.hint_visible = false;
            self.queue.push(Action::ClearFirewallHint);
        }
    }

    fn remember(&mut self, now: Time, fingerprint: Fingerprint, addr: SocketAddr) {
        if let Some(s) = self
            .sightings
            .iter_mut()
            .find(|s| s.fingerprint == fingerprint)
        {
            s.addr = addr;
            s.last_seen = now;
            return;
        }
        if self.sightings.len() >= MAX_SIGHTINGS {
            // Evict the stalest unpaired entry; paired ones are kept.
            let victim = self
                .sightings
                .iter()
                .enumerate()
                .filter(|(_, s)| !self.paired.contains(&s.fingerprint))
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(i, _)| i);
            match victim {
                Some(i) => {
                    self.sightings.swap_remove(i);
                }
                None => return,
            }
        }
        self.sightings.push(Sighting {
            fingerprint,
            addr,
            last_seen: now,
        });
    }

    /// When the beacon of `peer` will be considered stale.
    fn sighting_expiry(&self, peer: Fingerprint) -> Time {
        self.sightings
            .iter()
            .find(|s| s.fingerprint == peer)
            .map_or(Duration::ZERO, |s| s.last_seen + self.cfg.beacon_timeout)
    }

    fn sighting_fresh(&self, peer: Fingerprint) -> bool {
        self.sightings.iter().any(|s| s.fingerprint == peer)
    }

    /// A beacon of a paired peer arrived at `addr`.
    fn paired_beacon(&mut self, now: Time, fp: Fingerprint, addr: SocketAddr) {
        let initiator = initiates_handshake(self.me, fp);
        // One lost beacon does not count as "gone from there".
        let gone_after = self.cfg.beacon_interval * 3 / 2;
        match self.conn {
            Conn::Connected {
                peer,
                addr: here,
                ref mut beacon_here,
                ..
            } if peer == fp && here == addr => *beacon_here = now,
            // The peer moved while we were setting up: retry at the new
            // address right away (no session yet, so nothing to redirect).
            Conn::Initiating {
                peer, addr: old, ..
            }
            | Conn::Awaiting {
                peer, addr: old, ..
            } if peer == fp && old != addr => {
                self.begin(now, fp, addr);
            }
            // Connected, but the peer beacons from elsewhere. Probably its
            // IP changed and our session is stale. Beacons are forgeable, so
            // keep the session and only *try* a handshake there (rate
            // limited); it takes over only once it succeeds. A peer that also
            // still beacons from the session's address is reachable over two
            // networks (a cable between the PCs plus the normal LAN, a VPN):
            // leave a working session alone.
            Conn::Connected {
                peer,
                addr: old,
                ref mut next_probe,
                beacon_here,
                ..
            } if peer == fp
                && old != addr
                && initiator
                && now >= *next_probe
                && now.saturating_sub(beacon_here) >= gone_after =>
            {
                *next_probe = now + self.cfg.probe_interval;
                self.queue.push(Action::StartHandshake {
                    peer,
                    addr,
                    attempt: 1,
                });
            }
            // Searching: poll() starts connecting (single place for that).
            _ => {}
        }
    }

    /// Start (or restart) connecting to `peer` at `addr`.
    fn begin(&mut self, now: Time, peer: Fingerprint, addr: SocketAddr) {
        if initiates_handshake(self.me, peer) {
            self.queue.push(Action::StartHandshake {
                peer,
                addr,
                attempt: 1,
            });
            self.set_conn(Conn::Initiating {
                peer,
                addr,
                attempt: 1,
                phase: Attempt::InFlight {
                    timeout_at: now + self.cfg.handshake_timeout,
                },
            });
        } else {
            self.queue.push(Action::ExpectHandshake { peer, addr });
            self.set_conn(Conn::Awaiting { peer, addr });
        }
    }

    /// Timeouts and retries of the current connection.
    fn check_connection(&mut self, now: Time) {
        match self.conn {
            Conn::Searching => {}
            Conn::Connected { peer, last_rx, .. } => {
                if now.saturating_sub(last_rx) >= self.cfg.link_timeout {
                    self.lose(peer, LostReason::Timeout);
                }
            }
            Conn::Awaiting { peer, .. } => {
                if !self.sighting_fresh(peer) {
                    self.lose(peer, LostReason::Timeout);
                }
            }
            Conn::Initiating {
                peer,
                addr,
                attempt,
                phase,
            } => {
                if !self.sighting_fresh(peer) {
                    self.lose(peer, LostReason::Timeout);
                    return;
                }
                let mut phase = phase;
                let mut attempt = attempt;
                if let Attempt::InFlight { timeout_at } = phase {
                    if now >= timeout_at {
                        phase = Attempt::Backoff {
                            retry_at: now + retry_delay(&self.cfg, attempt),
                        };
                    }
                }
                if let Attempt::Backoff { retry_at } = phase {
                    if now >= retry_at {
                        attempt = attempt.saturating_add(1);
                        phase = Attempt::InFlight {
                            timeout_at: now + self.cfg.handshake_timeout,
                        };
                        self.queue.push(Action::StartHandshake {
                            peer,
                            addr,
                            attempt,
                        });
                    }
                }
                self.conn = Conn::Initiating {
                    peer,
                    addr,
                    attempt,
                    phase,
                };
            }
        }
    }

    fn lose(&mut self, peer: Fingerprint, reason: LostReason) {
        self.queue.push(Action::PeerLost { peer, reason });
        self.set_conn(Conn::Searching);
    }

    fn drop_if_unpaired(&mut self) {
        if let Some(peer) = self.conn.peer() {
            if !self.is_paired(peer) {
                self.lose(peer, LostReason::Unpaired);
            }
        }
    }

    /// Changes state and reports a status change, if any.
    fn set_conn(&mut self, conn: Conn) {
        let before = self.conn.status();
        self.conn = conn;
        let after = self.conn.status();
        if before != after {
            self.queue.push(Action::StatusChanged(after));
        }
    }
}

/// Pause before the attempt after failed attempt number `attempt` (1-based):
/// base, 2×base, 4×base, … capped at `handshake_retry_max`.
fn retry_delay(cfg: &LinkConfig, attempt: u32) -> Duration {
    let doublings = attempt.saturating_sub(1).min(16);
    cfg.handshake_retry_base
        .saturating_mul(1 << doublings)
        .min(cfg.handshake_retry_max)
}
