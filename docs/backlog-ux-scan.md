# Backlog: UX/UI/performance scan (18 nov 2026)

These findings come from a static scan of the code. Items 1–3 of the
recommended order are already built on `claude/nightly-2026-11-18`:
- version notice and "other PC has another version";
- honest latency labels;
- complete exclusive-mode warning;
- power throttling off;
- network thread without a syscall and an allocation per packet;
- level meter (local and other PC);
- "Bromfilter".

Built in the night run of 23 December 2026:
- U4 (three pages), I1 (orange only for warnings) and I3 (window height);
- U6 (record the hotkey) and U7 (name of the default device);
- I2 (icon, version info and manifest, written by `build.rs`).

This file holds what is still open, in the suggested order. IDs match the scan report.

## Open

### I4 — Experiment labels and version
**Problem:** the experiment labels are jargon ("Kleinere kruisreserve bij ongelijke periodes"). The version is now shown at the bottom of the window.

**Proposal:**
- one sentence per experiment saying what you might hear or notice;
- move the technical description to the hover text.

### U8 — "Hoor jezelf" test button
**Problem:** testing your mic or the gate is only possible with the other person present or via `--loopback` in the CLI.

**Proposal:**
- a button that plays the mic after the gate on your own headset for 10 s, using the same render path as the partner audio;
- the meter shows what happens at the same time;
- it stops automatically and shows "Test loopt" in the tray.

### F1b — Noise suppression (RNNoise) as an experiment
**Problem:** the Bromfilter only removes rumble. Noise that falls in the voice band while someone talks still goes through (keyboard, fan hiss).

**Proposal:**
- an experiment `ruisonderdrukking` with `nnnoiseless`, a pure-Rust RNNoise port, BSD-3;
- cost: ~10 ms extra delay (480-sample frames);
- off by default; compare with "Rondetijd meten";
- build it only if the Bromfilter plus the meter-guided sensitivity is not enough.

### P3 — 1000 packets/s per direction
**Status:** fine on a wired LAN (~1.4 Mbit/s, little CPU). It only becomes relevant if CPU or context switches ever stand out during gaming.

**Option:** send 2 ms frames when both periods are ≥ 2 ms. That needs a protocol change, so a version bump.

## Ideas that came up during building
- **Remote meter at 10 Hz:** while "Andere pc" is open, that PC sends ~100 B every 100 ms. If that ever matters: only while the window has focus.
- **Version check:** at present it only fires on a beacon from another *protocol* version. A different build with the same protocol is shown in "Andere pc" (version row plus warning), not in the tray.
