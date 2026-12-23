# Backlog — nachtrun 2026-12-23

Lens usage this run: performance 1 · latency 1 · robustness 3 · tests 1 · observability 1 · ux 3 · field 3 · prior-art 1 · deps 1 · security 1 · simplify 1 · roadmap 1 · instruments 2 · portability 1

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
| B14 | done | 7 | roadmap | U8 "Hoor jezelf" | harness | `hear_yourself_and_stop` |
| B15 | done | 7 | field | noise during speech: zero-delay band expander as experiment (alternative to RNNoise's 10 ms) | SNR benchmark | `src/denoise.rs`: steady noise −11 dB, between words −5 to −9 dB, voice −0.1 dB, 0.02 ms (synthetic Dutch speech) |
| B16 | done | 7 | roadmap | I2 manifest, icon, version info | Windows CI build, lab | written by `build.rs` without a crate; `tests/exe_resources.rs` runs on Windows CI |
| B17 | done | 6 | security | replayed session handshake can drop a live session | unit test | `tests/session_replay.rs` fails without the fix |
| B18 | done | 16 | robustness | start failure or crash is invisible (no console) → message, log line, automatic restart | lab with a planted panic | found while the lab's port was taken; back on the air in 3 s |
| B19 | done | 6 | ux | I4 plain experiment labels, in groups | lab | |
| B20 | done | 12 | performance | CPU use of the real app, with and without window | lab, release build | tray only 9.5 % of one core under Wine (network + capture 6 %); window redraws 10 x/s, now 4 x/s without focus |
| B21 | done | 12 | portability | run the release build that CI makes, not only our own | lab | found: PR builds had another version id for the same code; fixed in `build.rs` |
| B22 | done | 9 | observability | one summary line per conversation | unit tests | `src/tally.rs` |
| B23 | done | 9 | ux | volume above 100 % clips | distortion measured | 8 % → 0.3 % |
| B24 | done | 8 | ux | microphone blocked by Windows' privacy settings: say so, with a button | unit test | text + `ms-settings:` button; not tested on real Windows |
| B25 | done | 8 | ux | first start: nothing visible but a hidden tray icon → open the window until paired | lab | |
| B26 | dropped | - | latency | network thread without MMCSS priority | - | wrong lead: it already has it (`engine.rs`, `NetThread::run`) |
| B27 | done | 16 | instruments | is `stat_headroom` worth it on the real headsets? Forecast it during a normal conversation | model: forecast vs really on | gain within 1.8 ms (mostly < 0.5), ticks within 15 %; line in log and window |
| B28 | dropped | - | latency | ignore dropouts of the first seconds after a restart | - | already ignored for 2 s; longer has no field evidence, B27 will show it |
| B29 | done | 14 | prior-art | fill holes with the last pitch period (G.711 Appendix I) instead of silence | synthetic speech through the real playout, `examples/conceal.rs` | sound change around a hole 48.8 -> 10.7 dB; normal speech 11.0 dB; experiment, default off |
| B30 | dropped | - | security | `snow` 0.9.6: open advisories? | RustSec search | only RUSTSEC-2024-0011, fixed in 0.9.5 |
| B31 | done | 20 | field | after a dropout the controller inserts another 1-2 ms of silence although the buffer is full again (found while testing B29) | model, 48 runs of half an hour | fixed in the default behaviour: inserted silence -62 %, same delay, dropouts 66 -> 63 |
| B32 | done | 20 | latency | much smaller reserve because holes are filled (`lean_reserve`), forecast included | model 6 scenarios, speech with random stutters, 3 h drift | 6-14 ms less delay when the mic stutters, 24-111 filled holes per hour; default off |
| B33 | done | 16 | robustness | rubbish on the UDP port: no crash, no lost session, nothing audible | `tests/network_noise.rs`: 13,000 damaged or random packets in 4 s | nothing found; 0 frames lost; stays as a test |
| B34 | done | 9 | ux | log times in local time instead of UTC | unit test, lab | |
| B35 | done | 20 | latency | `lean_reserve`: also drop the fixed 3 ms for crossing bursts, let the statistics find it | model, 3 h drift, forecast | another 2-3 ms, 0-26 holes of 1 ms per hour |
| B36 | done | 6 | robustness | soak: memory, handles, threads of the real exe | lab, sampled every minute | 48 min: memory +0.2 MB, threads 10, handles 59, all flat; led to B37 |
| B37 | done | 25 | robustness | **bug, default behaviour:** drift controller ran to -1000 ppm on regular dips and threw away its own audio | soak log; model; regression test fails on the old code | 2 ms less delay with dips, nothing thrown away; more ticks when stalls exceed 20 ms |
| B38 | done | 15 | latency | after a freeze the delay stays high for 2-4 s (lab: VM pause, 260 ms in the buffer) | `a_backlog_is_gone_in_a_second` | 0.5-1.0 s |
| B39 | done | 20 | field | every hole and forced skip starts with a step in the waveform: the tick itself | `holes_start_without_a_step`, `a_forced_skip_does_not_click` | step 10574 -> 314, skips 2350 -> 474; default behaviour |
| B40 | done | 9 | field | other transitions that click: muting mid-word, volume slider | `mute_and_volume_do_not_click` | steps 301 and 245, plain tone 244 |
| B41 | done | 6 | simplify | public functions nobody uses | search, Windows clippy | four removed |
| B42 | done | 12 | ux | forecast of the conversation → one button to try that experiment | unit test, lab | lab: told 7.5 ms, measured 35 → about 26 ms on average (stuttering VM) |
| B43 | done | 20 | field | keyboard and mouse open the gate for 200 ms each ("vlagen van achtergrondgeluid") → experiment `short_clicks` | real recordings (PyPI `keyboardsounds`, used as data only), synthetic test in the repo | gate open while typing 86 → 25 % at normal level; voice intact |
| B44 | done | 12 | tests | everything switched on at once, through the realtime chain | harness and roundtrip with `LOCALVOICE_EXPERIMENTS` | 20.6 → 17.3 and 15.0 → 10.9 ms on the users' setup, no ticks; the harness cannot measure with `short_clicks` (its onset detector needs a sharp start) |
| B45 | done | 15 | observability | count where it stutters: mic, headset, packets (`src/stalls.rs`) | unit test; real exe in the lab, one app frozen 5x 60 ms | the freezes show up on the other PC as late packets, longest 80 ms |
| B46 | done | 6 | tests | drift regression test also with a clock difference of 200 ppm | model, 24 runs of 2x 30 min | default 0 ms discarded in all 12 combinations |
| B47 | done | 25 | robustness | **bug, default behaviour:** the other PC restarts its sound → up to 20 ms extra delay here for more than an hour | `an_interruption_is_not_a_reason_for_more_delay`; model table unchanged for gaps ≤ 30 ms; lab, 6 restarts | buffer after 0.8 s of silence 4.0 → 21.9 ms, now 4.0 → 4.0; lab target 17.8 → 31 ms after 2 restarts, now 16.9 → 21.9 after 6 (one real hiccup) |
| B48 | done | 8 | ux | **bug (partly from tonight):** `LocalVoiceCli --console` ignored rumble filter and experiments, and said nothing when there is no sound device | real exe in the lab, with and without sound | same settings as the app; "Geen geluid: ..." |
| B49 | done | 10 | measurement | does the fix of B47 change "Automatisch vergelijken"? | `tests/compare.rs`, old and new, 5 runs each, 3 of them on a busy machine | first and last measurement (both "Alles uit") differed 0.3 / 8.7 / 9.9 / 1.1 / 12.0 ms, now 0.2 / 1.4 / 0.8 / 2.2 / 0.3 ms |
| B50 | done | 15 | measurement | code from before tonight against now, same model, the users' setup | base checked out separately, 24 scenarios of 4x 30 min | quiet: no difference; with a stuttering mic 0.4-1.9 ms less by default, 2-12 ms with `lean_reserve` (see `docs/latency-research.md`) |
| B51 | done | 6 | tests | sending side of B47 had no test of its own | `an_audio_restart_skips_sequence_numbers` | |
