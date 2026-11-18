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

This file holds what is still open, in the suggested order. IDs match the scan report.

## Open

### U4 — Split the window into "Basis" and "Geavanceerd"
**Problem:** one long page holds:
- pairing;
- 9 settings, including meter and filter;
- 11 experiments;
- "Andere pc" with its own statistics;
- statistics;
- forget.

That is too much for the person who only wants to talk.

**Proposal:** two tabs, or a "Geavanceerd" header that is collapsed by default.
- **Basis:** status, pairing, volume, sensitivity + meter, Bromfilter, microphone, output, hotkey, remote control, version.
- **Geavanceerd:** low-latency mode, experiments, statistics, the round-trip measurement, the other PC's statistics, forget pairing.

**Acceptance:** at 100 % scaling, Basis fits in 540×600 without scrolling.

### I1 — Use the orange warning colour only for real warnings
**Problem:** `WARN` is also used for these, which are no warning:
- the experiments explanation;
- the round-trip tip;
- the "Koppeling vergeten?" confirmation;
- notices such as "Statistieken gekopieerd".

The low-latency note is already weak text.

**Proposal:** three styles:
- weak for explanation;
- normal for confirmations;
- orange only for "something is wrong or you need to act".

### I2 — Manifest and icon in the exe
**Problem:** there is no application manifest and no resource file.
- The process is not DPI aware until eframe opens a window. The tray icon is therefore made at 16 px and is probably blurry at 125–150 % (`ui/tray.rs::icon_size`).
- The exe has a generic icon in Explorer and no version info.

**Proposal:** a `build.rs` step with `embed-resource` or `winresource` (dependency rules: pinned, permissive licence, ≥ 14 days old) containing:
- a manifest with `PerMonitorV2` DPI awareness, `supportedOS` Windows 10/11 and Common Controls v6;
- an `.ico` generated from `circle_rgba`;
- `VERSIONINFO` with `crate::VERSION`.

Alternative without a crate: call `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)` before the tray icon is created.

### I3 — Window taller than the screen at 150 %
**Problem:** the window is 760 logical px. At 150 % on 1080p that is 1140 px, more than the screen.

**Proposal:**
- choose the start height from the monitor's work area, e.g. `min(760, 0.85 × work area)`;
- or make the window smaller once U4 is done.

### I4 — Experiment labels and version
**Problem:** the experiment labels are jargon ("Kleinere kruisreserve bij ongelijke periodes"). The version is now shown at the bottom of the window.

**Proposal:**
- one sentence per experiment saying what you might hear or notice;
- move the technical description to the hover text.

### U6 — Record the hotkey by pressing it
**Problem:** you have to type the hotkey as text and click "Toepassen".

**Proposal:** a "Wijzigen…" button that captures the next key combination (egui `InputState::events` with modifiers), checks it against `Hotkey` and registers it right away. Esc cancels.

### U7 — Name the device behind "Windows-standaard"
**Problem:** you cannot see which device the Windows default is.

**Proposal:** show "Windows-standaard (Arctis Nova 5)". `StreamInfo` already knows the opened device; the name can come along from `list_devices` (default flag).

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
