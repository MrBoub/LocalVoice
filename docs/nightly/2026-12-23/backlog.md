# Backlog — nachtrun 2026-12-23

Lens usage this run: performance 0 · latency 0 · robustness 2 · tests 1 · observability 0 · ux 2 · field 1 · prior-art 0 · deps 0 · security 0 · simplify 0 · roadmap 1 · instruments 1 · portability 0

Status: `ready` · `doing` · `done` · `parked` · `dropped`

| ID | Status | Score | Lens | Item (area → change) | Verify by | Result / evidence |
|---|---|---|---|---|---|---|
| B1 | done | 20 | instruments | `tools/wine-lab` → run the real exe on two virtual PCs | pairing by clicking works | found B2, B3, B4 within an hour |
| B2 | done | 20 | robustness | `engine.rs` → app must survive a sound device that does not open | `tests/audio_retry.rs` | was: whole app exits at start |
| B3 | done | 16 | ux | `app.rs` → starting the exe twice shows the window (spec) | lab | signal was sent, nobody listened |
| B4 | done | 15 | field | `gate.rs` → bleed ratio learns from double talk and then blocks your own voice | conversation benchmark: own voice passed vs bleed passed | own voice cut 36 % → 7 % in simulated double talk; adapts in 5 s instead of 3 s when she moves closer |
| B5 | done | 12 | robustness | `engine.rs` → bleed reference is measured after the volume slider; her voice in the room does not depend on it | unit test at 25 % volume | `ducking_reference_ignores_the_volume_slider` |
| B6 | done | 12 | ux | `settings.rs` → U4 split Basis / Geavanceerd, I1 colours, I3 height | lab screenshots | lab: three pages, Basis fits without scrolling |
| B7 | done | 12 | robustness | `app.rs` → beacon only to 255.255.255.255; Windows sends that out of one adapter only (VPN, Hyper-V, VirtualBox) | unit test for the address maths, lab | lab with a VPN default route: old build never connects, new one in 2 s; second network takes over in 2 s |
| B8 | done | 10 | ux | pairing countdown always shows 60 s | unit test + lab | lab: counts down |
| B9 | done | 10 | ux | show the PC name instead of "PC 035858" | lab | lab |
| B10 | done | 9 | ux | show that the other person is muted / has no sound | lab | lab |
| B11 | done | 9 | roadmap | U6 record the hotkey by pressing it | lab | `recording_a_hotkey` + lab (Ctrl+Shift+F9) |
| B12 | done | 8 | roadmap | U7 name of the Windows default device | lab | lab |
| B13 | done | 8 | instruments | automatic A/B test of the experiments, so the morning test takes one click | harness | lab: button → 4 steps → table; `tests/compare.rs`; 10 unit tests. Needs a gain larger than the spread between two identical runs |
| B14 | ready | 7 | roadmap | U8 "Hoor jezelf" | harness | |
| B15 | ready | 7 | field | noise during speech: zero-delay band expander as experiment (alternative to RNNoise's 10 ms) | SNR benchmark | |
| B16 | done | 7 | roadmap | I2 manifest, icon, version info | Windows CI build, lab | written by `build.rs` without a crate; `tests/exe_resources.rs` runs on Windows CI |
| B17 | done | 6 | security | replayed session handshake can drop a live session | unit test | `tests/session_replay.rs` fails without the fix |
| B18 | done | 16 | robustness | start failure or crash is invisible (no console) → message, log line, automatic restart | lab with a planted panic | found while the lab's port was taken; back on the air in 3 s |
