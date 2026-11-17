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
| M1 | Lokale loopback (WASAPI) | 🧪 klaar om te testen |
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
  main.rs             entry point (dun)
  lib.rs              library-root
  protocol.rs         pakketformaat + audioconstanten
  audio/
    convert.rs        apparaatformaat <-> mono i16 (platformonafhankelijk, getest)
    wasapi.rs         WASAPI capture/render, IAudioClient3, MMCSS (Windows)
    loopback.rs       M1-test: mic -> eigen headset met latency-statistieken
```

## M1 testen (lokale loopback)

1. Download `LocalVoice.exe` uit de laatste CI-run (zie hierboven).
2. Zet je headset als **standaardapparaat** in Windows (zowel microfoon als uitvoer). Gebruik een headset, géén speakers (rondzingen!).
3. Open een terminal in de map met de exe en start:
   ```
   .\LocalVoice.exe --loopback
   ```
4. Praat: je hoort jezelf. Elke seconde verschijnt een regel zoals:
   ```
   latency ~ 21.3 ms  (capture 10.0 + ring  0.4 + render 10.9)  underruns 0  overruns 0  ring-vol 0
   ```
5. Laat het ~5 minuten lopen en stuur me de output (begin + laatste regels). Let op:
   - **latency**: doel ≤ 15 ms (M1-criterium); realistisch 10–25 ms afhankelijk van de driver
   - **underruns/overruns** die blijven oplopen = tikjes of klokdrift (dat lossen we in M2 op)
   - De kopregels laten zien of je headset de **IAudioClient3 low-latency**-modus ondersteunt
