# LocalVoice

> **In English:** LocalVoice is a tiny voice link between two Windows PCs on the same wired network, for two people who game in the same room with headsets on. Audio goes straight from one PC to the other over UDP, encrypted, in 1 ms frames. No server and no account. It is written in Rust (WASAPI, Noise protocol, own jitter buffer and clock drift control). The app and most of the documentation are in Dutch; code comments are in English.

> **Hobbyproject.** Gemaakt voor eigen gebruik, grotendeels geschreven met Claude Code, en zonder garantie of ondersteuning. De versleuteling gebruikt bestaande bibliotheken (Noise via `snow`), maar geen beveiligingsexpert heeft het geheel gecontroleerd. Gebruik het alleen op een netwerk dat je vertrouwt.

Doodsimpele, (bijna) zero-latency voice-verbinding tussen twee Windows-pc's in dezelfde kamer, via het lokale netwerk. Bedoeld om samen te gamen terwijl je allebei in Discord zit: elkaar muten in Discord, direct met elkaar praten via LocalVoice.

- **Latency-doel:** ~20–30 ms mond→oor (shared mode), ~10 ms in lage-latency modus
- **Bediening:** tray-icoon + mute-sneltoets, verder niks
- **Beveiliging:** eenmalig koppelen met 4-cijferige code, daarna versleuteld

Volledig ontwerp: [`spec-localvoice.md`](spec-localvoice.md).

## Status

| Milestone | Wat | Status |
|---|---|---|
| M0 | Skeleton + CI | ✅ |
| M1 | Lokale loopback (WASAPI) | ✅ gebruikt op hardware |
| M2 | Jitterbuffer + klokdrift | ✅ simulatie / 🧪 hardware |
| M3 | Discovery + herstel na slaapstand/IP-wissel | ✅ zelftest / 🧪 hardware |
| M4 | Koppelen (code) + versleuteling | ✅ zelftest en hardware |
| M5 | Tray, sneltoets, instellingen | ✅ end-to-end in de Wine-lab (`tools/wine-lab`) / 🧪 hardware |
| M6 | Noise gate + slimme demping | ✅ unit tests en hardware |
| M7 | Device hot-swap + firewall-helper | 🧪 alleen type-gecheckt |
| M8 | Lage-latency modus, autostart | ✅ exclusive getest op hardware / 🧪 autostart |
| M9 | Instellingen van de andere pc op afstand | ✅ unit + integratietest / 🧪 hardware |

✅ = automatisch getest (unit tests en/of zelftest-harnas), 🧪 = moet nog op echte Windows-pc's getest worden.

## Downloaden

Elke push bouwt `LocalVoice.exe` op een Windows-runner: **Actions → laatste CI-run → Artifacts → LocalVoice** (je moet daarvoor bij GitHub zijn ingelogd).

De exe is niet ondertekend. Windows SmartScreen toont bij de eerste start "Windows heeft uw pc beschermd" → **Meer info → Toch uitvoeren**.

## Gebruik

Het artifact bevat twee bestanden uit dezelfde code:

- **`LocalVoice.exe`**: de tray-app (geen consolevenster). Dubbelklikken of laten autostarten.
- **`LocalVoiceCli.exe`**: dezelfde app als gewone console-app, voor test en diagnose:

| Commando (PowerShell, in de map van de exe) | Wat |
|---|---|
| `.\LocalVoiceCli.exe --selftest` | Zelftest zonder headset: twee complete engines met gesimuleerde geluidskaarten en netwerk (~75 s) |
| `.\LocalVoiceCli.exe --console` | De echte engine zonder venster, statistieken in de terminal |
| `.\LocalVoiceCli.exe --console --pair` | ... en meteen koppelen (op beide pc's binnen 60 s starten) |
| `.\LocalVoiceCli.exe --loopback` | Microfoon → eigen headset (latency van je eigen hardware) |
| `.\LocalVoiceCli.exe --model` | Latency-model in gesimuleerde tijd (onderzoek, zie [`docs/latency-research.md`](docs/latency-research.md)) |

**Instellingen op afstand:** in het instellingenvenster staat het tabblad **Andere pc** met, zodra de pc's verbonden zijn, de schuiven, apparaten, lage-latency modus en live statistieken van de andere pc. Wijzigen kan alleen als op die pc het vinkje **Op afstand → Andere pc mag mijn instellingen wijzigen** aan staat (standaard aan). Een wijziging wordt op die pc opgeslagen en daar gemeld.

**Hoor jezelf:** knop op het tabblad **Basis**. Je hoort 20 seconden je eigen microfoon zoals de ander hem krijgt (na bromfilter en gate), handig om de gevoeligheid alleen in te stellen.

**Ruis dempen (experiment):** tabblad **Geavanceerd**, Experimenten, groep "Minder ruis", op de pc met de ruizige microfoon. Voegt geen merkbare vertraging toe (0,02 ms), maar is alleen met nagebootste spraak gemeten.

**Toetsenbord en muis minder horen (experiment):** groep met ruis. Een toetsaanslag houdt de gate normaal 0,2 s open, zodat je tijdens het gamen bijna steeds kamergeluid meestuurt. Hiermee sluit hij na een klik vrijwel meteen; zodra je praat werkt hij gewoon. Zet het aan op de pc waar het toetsenbord staat; de ander hoort het verschil.

**Tikjes wegwerken (experiment):** groep "Bij haperingen". Vult een gat van een paar ms met de voortzetting van de stem in plaats van stilte, zonder vertraging. De variant **Tikjes wegwerken + kleine reserve** houdt daarbij ook de buffer korter: in het model 2 à 3 ms sneller, en 5 tot 12 ms als de draadloze microfoon van de ander hapert. Of dat bij jullie zo is, staat na elk gesprek (langer dan een halve minuut) in de log en onder Statistieken.

**Automatisch vergelijken:** knop op het tabblad **Geavanceerd**. Probeert de experimenten die op die pc vertraging kunnen schelen na elkaar en laat de andere pc telkens de echte rondetijd meten (2 à 3 minuten). Druk hem in op de pc met de traagste headset en houd intussen de microfoon van die headset tegen de eigen oorschelp. De knop zet zelf niets blijvend aan.

**Na een fout:** crasht LocalVoice, dan staat de oorzaak in het logbestand (regel `CRASH:`) en start het zichzelf opnieuw.

**Logbestand:** `%APPDATA%\LocalVoice\localvoice.log` (max 1 MB, daarna `localvoice.log.1`). Bevat start, gekozen apparaten, verbindingen, meldingen, elke tik/underrun/verlies met tijdstip, elke minuut de statistieken en na elk gesprek een samenvatting (`Gesprek: ...`). In het instellingenvenster: **Geavanceerd → Statistieken → Logmap openen** en **Statistieken kopiëren**.

**Waar hapert het?** De samenvatting van het gesprek (log en Statistieken) telt op drie plekken wat meer dan 3 ms te laat kwam: de microfoon en de koptelefoon van deze pc, en de pakketten van de andere pc. Leg de regels van beide pc's naast elkaar:

| Te laat | Oorzaak |
|---|---|
| pakketten hier **en** microfoon daar | de (draadloze) microfoon van de andere pc |
| alleen pakketten hier | netwerk: kabel, switch, wifi |
| koptelefoon hier | deze pc is te druk, of het geluidsapparaat |

Instellingen en de koppeling staan in `%APPDATA%\LocalVoice\` (`config.toml`, `identity.key` versleuteld met DPAPI).

### Eerste keer koppelen

1. Start `LocalVoice.exe` op beide pc's (Windows-firewall: **Toestaan**); het venster opent vanzelf.
2. Klik op één pc op **Koppelen** en op de andere binnen 60 s ook. Beide tonen dezelfde 4-cijferige code → op beide bevestigen.
3. Daarna verbinden ze automatisch bij elke start.

Zonder venster (console-variant):

1. Op beide pc's: `.\LocalVoiceCli.exe --console --pair` (Windows-firewall: **Toestaan**).
2. Beide tonen dezelfde 4-cijferige code → op beide `j` + Enter.
3. Daarna verbinden ze automatisch bij elke start (`--console` of de tray-app).

## Zelftest-harnas

`--selftest` (en `cargo test`, ook in CI) draait twee volledige LocalVoice-engines in één proces:
gesimuleerde geluidskaarten met eigen klok (drift in ppm, verschillende periodes), een netwerk-emulator
(vertraging, jitter, verlies) en echte UDP via localhost. Het testsignaal (440 Hz-tonen) wordt aan de
ontvangende kant geanalyseerd op **latency** (onset-tijd), **tikjes** en **gaten**. Scenario's: standaard
headsets, verschillende headsets (10 ↔ 2,67 ms), low-latency, eerste keer koppelen met code,
jitter + verlies, slaapstand/IP-wissel. De drempels zijn ruim gezet voor gedeelde CI-machines, waar
threads tot 10+ ms te laat wakker worden; de output toont die vertraging.

## Bouwen

```
cargo build --release
cargo test
```

Vereist Rust ≥ 1.95 (msvc-toolchain op Windows).

## Projectstructuur

```
src/
  main.rs            modi: tray / --console / --loopback / --selftest
  app.rs             tray-app: UI <-> engine, config, watchers (Windows)
  engine.rs          discovery + koppelen + versleutelde sessie + audio + gate
  link.rs, link/     discovery/liveness-toestandsmachine (beacons, tie-break, firewall-hint)
  crypto.rs, crypto/ X25519-identiteit, Noise XX (koppelen + code), Noise KK (sessie), AEAD, replay-venster
  measure.rs, roundtrip.rs   rondetijd meten met chirps
  compare.rs         automatisch vergelijken van experimenten
  conceal.rs         gaten in de stem opvullen (experiment)
  denoise.rs         ruis dempen zonder vertraging (experiment)
  tally.rs           samenvatting per gesprek
  stalls.rs          tellen waar het hapert (microfoon, koptelefoon, pakketten)
  playout.rs         jitterbuffer-sturing, resampler, klokdrift-regelaar, verlies-maskering
  jitter.rs          jitterbuffer (volgorde, verlies, te laat, dubbel)
  gate.rs            noise gate + slimme demping (echo van partner)
  protocol.rs        pakketformaten
  config.rs          config.toml + sneltoets-parser
  ui_model.rs        UI <-> engine contract (portable, getest)
  ui/                tray, sneltoets, instellingenvenster (Windows)
  platform/          autostart, firewall, single instance, crash-herstart, device/power-watchers (Windows)
  harness.rs         zelftest-harnas (netwerk-emulator, analyse, scenario's)
  audio/
    backend.rs       AudioBackend-trait + WASAPI-adapter (apparaatkeuze, exclusive-fallback)
    wasapi.rs        WASAPI capture/render, IAudioClient3, exclusive mode (Windows)
    sim.rs           gesimuleerde geluidskaart voor het harnas
    convert.rs       apparaatformaat <-> mono i16
    loopback.rs      --loopback (Windows)
```

## Licentie

LocalVoice valt onder de [MIT-licentie](LICENSE). De bibliotheken en lettertypen in de exe hebben hun eigen, vergelijkbare licenties; de teksten staan in [`THIRD-PARTY-LICENSES.txt`](THIRD-PARTY-LICENSES.txt). Dat bestand vernieuw je na een wijziging in `Cargo.lock` met `python3 tools/third_party_licenses.py`. Geef je de exe door, geef dan beide bestanden mee.

LocalVoice heeft geen band met Discord, SteelSeries of Microsoft; die namen staan er alleen om uit te leggen waar het mee samenwerkt.
