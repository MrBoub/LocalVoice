# LocalVoice

Doodsimpele, (bijna) zero-latency voice-verbinding tussen twee Windows-pc's in dezelfde kamer, via het lokale netwerk. Bedoeld om samen te gamen terwijl je allebei in Discord zit: elkaar muten in Discord, direct met elkaar praten via LocalVoice.

- **Latency-doel:** ~20–30 ms mond→oor (shared mode), ~10 ms in lage-latency modus
- **Bediening:** tray-icoon + mute-sneltoets, verder niks
- **Beveiliging:** eenmalig koppelen met 4-cijferige code, daarna versleuteld

Volledig ontwerp: [`spec-localvoice.md`](spec-localvoice.md).

## Status

| Milestone | Wat | Status |
|---|---|---|
| M0 | Skeleton + CI | ✅ |
| M1 | Lokale loopback (WASAPI) | ⏳ |
| M2 | Twee pc's, jitterbuffer + drift | — |
| M3 | Discovery + herstel | — |
| M4 | Koppelen + versleuteling | — |
| M5 | Tray, sneltoets, instellingen | — |
| M6 | Noise gate + slimme demping | — |
| M7 | Device hot-swap + firewall | — |
| M8 | Lage-latency modus, autostart, v1.0 | — |

Elke milestone heeft een GitHub-issue met scope en acceptatiecriteria.

## Downloaden

Elke push bouwt `LocalVoice.exe` op een Windows-runner: **Actions → laatste CI-run → Artifacts → LocalVoice**.

De exe is niet ondertekend. Windows SmartScreen toont bij de eerste start "Windows heeft uw pc beschermd" → klik **Meer info → Toch uitvoeren**.

## Bouwen

```
cargo build --release
```

Resultaat: `target/release/LocalVoice.exe`. Vereist Rust stable (msvc-toolchain op Windows).

## Projectstructuur

```
src/
  main.rs       entry point (dun)
  lib.rs        library-root
  protocol.rs   pakketformaat + audioconstanten
```
