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
### 02:01 B4, B5, B8–B10 — Gate in double talk, names, mute status, countdown → done
- Change: bleed ratio follows the 30 % quantile instead of the median; ducking reference before the volume slider; PC names, "de ander heeft de microfoon gedempt", real countdown.
- Evidence: `conversation_benchmark` (36 % → 7 % cut), full suite green (lib 223, 4 integration files, harness, roundtrip), lab.
- Trade-off noted: after she moves closer the gate needs ~5 s instead of ~3 s to adapt.

### 02:10 B7, B17 — Discovery on every network, handshake replay → done
- Change: beacons to every subnet broadcast; a peer on two networks no longer disturbs the session; a new session takes over only after its first valid packet.
- Evidence: lab A/B with a VPN-like default route (old: never, new: 2 s); unplugging one of two cables: other one takes over in 2 s; `tests/session_replay.rs` fails without the fix.
- Clippy asked for a type alias in the new test; fixed before the push.

### 02:15 B6, B11, B12 — Window in three pages, press-to-record hotkey, device names → done
- Change: Basis / Andere pc / Geavanceerd, mute button, autostart box, neutral messages no longer orange, name behind "Windows-standaard" (also of the other PC).
- Evidence: unit tests for the recorder and the texts; lab screenshots; recorded Ctrl+Shift+F9 by pressing it.

### 02:36 B13, B16, B18 — Automatic comparison, icon + manifest, visible crashes → done
- Change: "Automatisch vergelijken" tries the promising experiments on this PC while the other PC measures the round trip each time; icon, version info and DPI manifest; a crash is logged and the app restarts itself.
- Evidence: lab run of the button from start to table; `tests/compare.rs`; planted panic in the lab: reconnected after 3 s, second crash shortly after gives a message instead of a loop.
- Lesson: in the simulation two identical runs differed by 8 ms (one dropout right after a restart makes the buffer larger for minutes). The first version of the button called a winner anyway; now a gain must exceed that difference.
- Decision: experiments are never switched on by the comparison itself, only by a click afterwards.

### 03:00 B14, B15, B19-B25 — Self-listening, noise without delay, CI build in the lab → done
- Change: "Hoor jezelf"; experiment `noise_expander` (dynamic equaliser, 0.02 ms); plain experiment labels; limiter; privacy message; summary per conversation; window opens until paired; version id.
- Evidence: synthetic Dutch speech (espeak-ng) with three kinds of noise at two levels: steady noise -11 to -12 dB, between words -5 to -9 dB, voice -0.1 dB. First version only reached -0.7 dB: peaks were compared with a floor that was statistically too low.
- Discovery round (performance, latency, observability, portability): one wrong lead (B26), noted so nobody follows it again.
- CI on 983ec71 green, including `tests/exe_resources.rs` on Windows; its exe runs in the lab.
- Found by the full check: with every experiment named in it, the status message to the other PC came within 94 bytes of its limit. It now only names what is on (test: all of them on still fits).
- Full check green (lib 247, 7 integration files, harness 110 s, roundtrip 5). The container restarted at 02:59; nothing lost, the lab has to be started again.

### 03:28 B27 — Forecast of `stat_headroom` during a normal conversation → done
- Change: a shadow calculation in the playout; after the conversation the log says how many ms the experiment would have saved and how many extra ticks it would have cost.
- Evidence: 8 model scenarios, 3 x 1 hour each, forecast against really switching it on (table in `docs/latency-research.md` F). Permanent short test.
- Lesson: an hour of model time costs 13 s optimised; the first debug run was stopped after 6 minutes.

### 03:40 B29 — Fill dropouts with voice instead of silence → done (experiment)
- Change: `src/conceal.rs`, experiment `conceal_pitch`, off by default. No delay.
- Evidence: 51 holes in 50 minutes of synthetic speech through the real playout; worst 10 ms within 40 ms of a hole changes 10.7 dB in sound, as much as normal speech does (11.0 dB); with silence 48.8 dB.
- Discovery round: prior art, dependencies, security. Radio of the Nova 5: one review measured about 15 ms, nothing software can remove.

### 03:56 B31 — Second hole after every dropout → fixed (default behaviour)
- Found because the test of B29 stayed below its threshold: not the threshold but the controller was wrong.
- Two guesses of mine about the dip were wrong first (period of the test tone, cross-fade out of phase); printing the counters showed it.
- Tried three variants in the model; the one that also drops the 1 ms reserve is 0.7 ms faster but has 80 instead of 66 dropouts, so not taken.

### 04:18 B32 — Small reserve, because holes are filled → done (experiment)
- Change: `lean_reserve`; forecast of both reserve experiments during a normal conversation; `examples/conceal.rs` plays a recording with random stutters.
- Evidence: `docs/latency-research.md` F. Compared rank 3/10/20 and three controller settings; hold and cross-fade lengths made no difference, so left alone.
- Honest limit: synthetic speech, nobody has listened. Whether it helps depends on how often the headset really stutters; the log will tell after one evening.
- **Process error:** 703614b was pushed while the harness had failed in that round (the commit script did not look at the result; it does now). Cause: the VM woke a thread late. Compared with the previous code in 14 alternating runs: a dropout in 2 (old) and 3 (new) of 14, always with 5-20 ms wake-up delay; the change of B31 only acts after a dropout. Two more full harness runs were green.

### 04:58 B33-B36 — Rubbish test, local log times, smaller fixed margin, soak → done
- Self-review of tonight's changes: found a night of standby counted as conversation time (fixed) and a misplaced comment.
- `lean_reserve` without the fixed crossing margin: her voice to PC1 in the model 23.2 -> 11.2 ms with a gap every two minutes.

### 05:30 B37 — Drift controller ran away on regular dips → done
- **Seen:** soak test of the real exe: no clock difference, yet 50 ms of audio thrown away per minute and the controller at -1000 ppm.
- **Cause:** it steered on the lowest trough of 2 s (every dip counts four times), while anything over target + 5 ms is thrown away without counting. One-sided, so it winds up.
- **Tried:** counting the thrown-away part, clamping dips (both only soften it), steering on the second- or third-lowest trough. Third-lowest within the headroom: nothing thrown away, identical without dips.
- **Downside, measured:** stalls of up to 30 ms every 10 s: 37 -> 69 dropouts per hour, because the overfull buffer used to hide some.
- `robust_trough` was a weaker form of this and is gone; old configs with that key still load.
- Soak: 48 minutes, memory, threads and handles flat.

### 05:56 B38, B39 — Faster recovery after a freeze, holes without a tick → done
- Lab with the repaired exe: 0-5 thrown-away frames in quiet minutes instead of 40-50. The VM itself froze once: 170-260 ms piled up on both PCs and took about 10 s to go.
- Both are default behaviour, each with a test that fails on the old code.
- Synthetic speech, a radio gap every 2 s, default settings: audible jumps 829 -> 3 per hour (B37 and B39 together).
- My first version of the hole test had a jump in its own test signal; fixed in the test signal, threshold unchanged.

### 06:28 B40-B42 — Discovery round (simplify, field, ux); smooth mute and volume, advice button → done
- Same step measurement as for the holes, now on the other transitions.
- Advice button seen, clicked and followed in the lab with the real exe.
- Lab: PC B once did not start because the previous instance still held the port; the app said so in the log. Lab problem (stop and start within 0.5 s), not changed.

### 06:52 B43 — Keyboard keeps the gate open → experiment `short_clicks`, done
- **Lead:** the user reported gusts of background noise. A key press lasts 6-36 ms, but the gate then stays open for 200 ms.
- **Measured** with recordings of 13 real keyboards and mice, room noise at -58 dBFS, two synthetic Dutch voices. Nine settings tried; chosen for the least loss on very soft speech.
- **Tuning:** a longer fade-in makes clicks softer still (-8 dB instead of -5) but starts to shave word beginnings. Kept at 10 ms.
- Not tested with a real headset mic in front of a real keyboard.

### 07:10 B44 — All experiments on at once → done
- First run failed completely: 0 tones found. I suspected `noise_expander` (a steady tone is noise to it); wrong. It was `short_clicks`: 10 ms fade-in against an onset detector that wants 1 ms. All other 13 on: all nine scenarios pass.
- Test left as it is; the limit is written down in `docs/latency-research.md`.

### 07:30 B45, B46 — Where does it stutter → done
- **CPU with all sound experiments on** (real exe, Wine, one core): 15.6 → 18.4 %, all of it in the mic thread. Memory unchanged. No action.
- **Gate in the first seconds:** her voice alone passes 5-15 % in the first 2 s, 0 % after that. When both talk 43 % of it passes, but then our own voice is there too. No change worth making; test removed.
- **Counters:** in the lab the mic is "late" 32 times a second, because Wine delivers sound in chunks of 10 ms while it reports 3 ms. Real Windows numbers are unknown; the morning log will tell.

### 08:14 B47 — A restart of the other PC's sound cost delay for the rest of the evening → fixed
- Found by rereading tonight's own changes; the bug itself is older. Every changed setting, headset or experiment on one PC restarts its sound; the other PC took the silence for a hiccup and raised its reserve, which shrinks 1 ms per 5 min.
- **Tries:** starting over after 100 ms of silence, then 40 ms: right in the model, not enough in the lab (the silence is shorter there, followed by an uneven start). So the sender now also skips 640 sequence numbers; the receiver already started over on such a jump, but kept the reserve logic running.
- No change for hiccups up to 30 ms (16 model scenarios compared).
- **Lab limit:** switching on exclusive mode ends the app under Wine (`RoOriginateErrorW` is missing there; it exists in Windows).

### 08:27 B48 — Console mode behaves like the app → done
- Since tonight the engine keeps running without a sound device, so the console no longer stopped with an error there: it now says so and keeps trying.

### 08:41 B49 — CI red on `b036d29` (push run), green on the same commit (PR run)
- `compares_on_the_users_kind_of_pcs`: two of three measurements were "not reliable" on the Windows runner, with 3 hiccups in the third. Same commit, second run: passed. Locally 5 of 5, also with the processor fully busy. Treated as a busy runner, **not proven**; test unchanged, failed job started again.
- Looking into it showed that B47 mattered here too: each step of the comparison restarts the sound, so the old version added delay with every step and could favour the wrong setting. The control measurement drifted up to 12 ms, now at most 2.2 ms. The spread within one measurement became a little larger (0.8 → 1.2 ms on average, limit 8).
- Heavily overloaded (14 busy loops on 4 cores), 4 runs each: both versions pass 4 of 4. Difference between first and last: old 16.6 / 15.4 / 12.8 / 5.4 ms, new 4.6 / 5.4 / 6.9 / 2.5 ms. CI on the next commit (`bb789e1`): both runs green.

### 08:57 B50 — Before and after, side by side → done
- By default and with a mic that does not stutter **nothing got faster tonight**. The gains are in what happens around hiccups and restarts, and in the experiments. Goes into the report like that.
- README: console pairing named the wrong exe; `stalls.rs` added.
- The failed job on `b036d29`, started again: green. So of the first four runs with that code three passed at once and one at the second try.

### 09:03 B51 — Test for the sending side of B47 → done

### 09:14 Second red CI run: is B47 to blame? → no
- `05d496e` (push run, documentation only): `round_trip_matches_simulated_chain` lost 2 of 5 chirps; the log shows a thread waking **531 ms** late. The PR run of the same commit passed.
- Before `b036d29` every run of the night was green at the first try, after it 2 of 7 were red, so "busy runner" was not good enough. Test: `tests/compare.rs` of before and after B47, the whole process frozen every 7 s, 4 runs each. Frozen for 60 ms: old 1 of 4 passed, new 4 of 4. Frozen for 500 ms: old 1 of 4, new 3 of 4. The new code copes better; the tests cannot stand a runner that stops. Tests unchanged, failed job started again.

### 09:15 Wrap-up
- Full local check green on `0d0d672`; CI green on `0d0d672` and `0dbc64b` (push and PR runs), and on both failed jobs after starting them again.
- Draft PR 11 updated, page with chart and clips made, both scheduled tasks gone, lab closed.

**run ended 09:32**
