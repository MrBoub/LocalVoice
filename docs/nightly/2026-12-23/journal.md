# Journal — nachtrun 2026-12-23

- **Started:** 01:35 CET · **Wrap-up at:** 09:15 · **Deadline:** 10:00
- **Branch:** `claude/nightly-2026-11-18` (continued: the user wants one branch with everything) @ `978cea8`, draft PR 11
- **Triggers:** heartbeat `trig_01AJ5sJBVuJZ4NZFym8BQ2dr` (hourly at :23) · wrap-up `trig_016n6w2VHz8zpyNCrjLmAssH` (09:15)
- **Baseline:** fmt ok · clippy Windows ok (66 s) · lib 216 passed (76 s) · level_meter 3, remote_control 1, udp_path 1 (3 s) · harness 1 (110 s) · roundtrip 5 (30 s)
- The user went to sleep right after asking: no questions, decisions are recorded here.

---
### 01:51 B1–B3 — Wine-lab, survive missing devices, second start → done
- Change: the real Windows exe now runs on two virtual PCs (`tools/wine-lab`). It found two bugs at once: the app quit when a sound device did not open at start, and a second start did nothing. Both fixed; "no sound" is now shown even while connected.
- Evidence: `tests/audio_retry.rs` (2), `no_sound_is_a_problem_even_while_connected`; lab: pairing by clicking, code equal on both, connected. Lint both targets ok, lib 217, integration 4 files ok.
- Next: B4 (seen in the lab: loud double talk closes both gates).
