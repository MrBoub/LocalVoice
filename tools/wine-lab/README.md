# Wine-lab: two virtual PCs with the real app

Runs the actual Windows build of LocalVoice twice on one Linux machine, each in
its own network, screen, Wine prefix and with its own virtual headset. Made for
checking what the unit tests and the harness cannot see: the window, the tray,
pairing by clicking, settings, restarts and the WASAPI code path.

```bash
sudo ./lab.sh deps && sudo ./lab.sh up
sudo ./lab.sh start fresh && sleep 8 && sudo ./lab.sh talk && sudo ./lab.sh open
sudo ./lab.sh shot /tmp/shot.png     # both screens side by side
```

**What it does not tell you:** latency and glitches. Wine's audio engine is not
the Windows one: it has no low-latency shared mode (`GetSharedModeEnginePeriod`
is not implemented) and no exclusive mode on PulseAudio. Use the latency model
(`--model`), the harness (`--selftest`) and real PCs for that.
