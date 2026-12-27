# LocalVoice — Spec

> Doodsimpele, (bijna) zero-latency voice-verbinding tussen twee Windows-game-pc's in dezelfde kamer, via het lokale netwerk.

**Status:** Approved for implementation · **Datum:** 2026-11-17 · **Modus:** Greenfield

---

## In één oogopslag

| | |
|---|---|
| **Wat** | Een tray-app die twee pc's automatisch met elkaar verbindt voor een direct voice-gesprek |
| **Waarom** | Samen gamen in één kamer, allebei in Discord met vrienden. Jullie muten elkaar in Discord en praten direct via LocalVoice |
| **Platform** | Windows 10/11, beide pc's bekabeld |
| **Taal** | Rust, één portable `.exe` |
| **Latency-doel** | ~20–30 ms van mond tot oor in shared mode, ~10 ms in lage-latency modus (exclusive) |
| **Bediening** | Tray-icoon, globale mute-sneltoets met piepje, één instellingenvenster |
| **Beveiliging** | Eenmalig koppelen met een 4-cijferige controlecode. Daarna is alle audio versleuteld en geauthenticeerd |

---

## Probleem

Jullie gamen in dezelfde kamer en dragen allebei een headset, waardoor je elkaar slecht hoort. Via Discord praten kan wel, maar dat loopt via een server op internet. Dat kost 50–150 ms en kost bandbreedte. Bestaande LAN-tools zoals SonoBus, VBAN/Voicemeeter en Mumble lossen dit technisch op, maar hebben te veel knoppen en opties.

**Doel:** een programma dat je start en dat gewoon werkt. Het is ook een leerproject, dus de architectuur moet begrijpelijk en goed gedocumenteerd zijn.

## Goals & Non-Goals

**Goals**
- Twee kanten tegelijk praten, met zo min mogelijk vertraging tussen precies twee gekoppelde pc's
- Geen configuratie nodig na de eerste keer koppelen. Opstarten betekent automatisch verbinden
- Werkt naast Discord. Discord blijft je mic gebruiken in de standaardmodus
- Zo min mogelijk knoppen. Elke instelling moet zijn plek verdienen
- Uren stabiel: geen tikjes en geen vertraging die langzaam oploopt

**Non-goals**
- Meer dan 2 deelnemers
- Verbinding via internet of WAN
- macOS of Linux
- Game-audio of muziek delen
- Opnemen
- Integratie met Discord, zoals automatisch muten
- Een installer (MSI)

---

## Gebruikersflow

### Eerste keer (koppelen)
1. Start `LocalVoice.exe` op beide pc's. Windows-firewall vraagt toestemming: klik "Toestaan".
2. Rechtsklik op het tray-icoon en kies **Koppelen…**. Doe dit op beide pc's binnen 60 s.
3. Beide schermen tonen dezelfde **4-cijferige code**. Klopt die, dan klik je op beide pc's op "Bevestigen".
4. Klaar. De pc's onthouden elkaar en het gesprek start direct.

### Daarna (elke sessie)
1. Pc aan. LocalVoice start mee als het vinkje "Starten met Windows" aan staat.
2. De pc's vinden elkaar binnen ~1 s. Het icoon wordt **groen** en je hoort elkaar.
3. Mute met de sneltoets (standaard `Ctrl+Alt+M`). Het icoon wordt **rood** en je hoort een laag piepje. Opnieuw drukken geeft een hoog piepje.

### Tray-icoon

| Kleur | Betekenis |
|---|---|
| 🟢 Groen | Verbonden, mic open |
| 🔴 Rood | Verbonden, gemute |
| ⚪ Grijs | Zoekt naar de andere pc |
| 🟠 Oranje | Probleem. De tooltip of melding legt uit wat er mis is, bijvoorbeeld de firewall of een apparaat |

### Tray-menu (rechtsklik)
```
● Verbonden met PC-NAAM (24 ms + headsets)
──────────────
Dempen                    Ctrl+Alt+M
Instellingen…
Koppelen…
──────────────
☑ Starten met Windows
Afsluiten
```

### Instellingenvenster (egui, alleen op verzoek)
- **Volume** van de ander (schuif)
- **Gevoeligheid** van de mic (schuif). Dit is een correctie op de automatische drempel
- **Microfoon / Uitvoer**: "Windows-standaard" (standaard) of een vast apparaat
- **Lage-latency modus** (vinkje) met waarschuwing: *"Discord kan je microfoon dan niet gebruiken."*
- **Sneltoets** voor dempen
- **Statistieken** (inklapbaar, voor het leren): end-to-end latency, buffervulling, resample-ratio, pakketverlies, underruns, gate-status

---

## Technical Design

### Architectuur

```
            PC A                                         PC B
┌─────────────────────────────┐              ┌─────────────────────────────┐
│ Mic ─► Capture thread       │              │       Render thread ─► 🎧   │
│        (WASAPI, MMCSS)      │              │       (WASAPI, MMCSS)       │
│          │ downmix→mono     │              │          ▲ upmix            │
│          ▼                  │              │          │                  │
│        Gate + smart duck ◄──┼─ ref (remote │        Resampler (drift)    │
│          │                  │   level)     │          ▲                  │
│          ▼                  │              │        Jitter buffer        │
│        Packetizer 1 ms      │              │          ▲                  │
│          │ SPSC ring        │              │          │ SPSC ring        │
│          ▼                  │   UDP 47820  │          │                  │
│        Net TX (encrypt) ────┼──────────────┼──► Net RX (decrypt, replay) │
└─────────────────────────────┘              └─────────────────────────────┘
        (en precies hetzelfde in omgekeerde richting)

Main thread: Win32 message loop ─ tray-icon, global-hotkey, egui settings window,
             device notifications, power/netwerk events
Control:     discovery, keepalive, pairing, session handshake (eigen thread)
```

### Threads
| Thread | Prioriteit | Taak |
|---|---|---|
| Main | normaal | Win32 message loop: tray, hotkey, egui, `WM_POWERBROADCAST`, device-notificaties |
| Capture | MMCSS "Pro Audio" | Event-driven WASAPI-capture → mono → gate → frames in een SPSC-ring |
| Net TX | hoog | Frames uit de ring halen → versleutelen → `send_to` |
| Net RX | hoog | `recv_from` → ontsleutelen → replay-check → jitterbuffer |
| Render | MMCSS "Pro Audio" | Jitterbuffer → resampler → upmix → WASAPI-render, plus lokale piepjes erin mixen |
| Control | normaal | Discovery, keepalive, handshake, pairing, liveness |

**Harde regel:** in de capture- en render-thread wordt geen geheugen aangemaakt, niets vergrendeld, niet gelogd naar disk en geen GUI-state aangeraakt. Communicatie loopt alleen via lock-free SPSC-ringbuffers (`rtrb`) en atomics.

### Audio-pipeline

**Formaat op de draad:** PCM, 48 kHz, 16-bit, mono, **frames van 1 ms** (48 samples = 96 bytes; protocolversie 2, tot en met versie 1 waren het frames van 5 ms). Er is geen codec: Opus zou ≥5 ms extra vertraging geven, en ~1,4 Mbit/s inclusief headers stelt op ethernet niets voor. Gangbare apparaatperiodes (3 ms, 10 ms) zijn hele milliseconden, dus een capture-periode wordt meteen verstuurd zonder te wachten tot een frame vol is (zie `docs/latency-research.md`).

**Capture**
- Shared mode (standaard): `IAudioClient3::InitializeSharedAudioStream` met de kleinste periode die het apparaat ondersteunt. Dat is vaak 10 ms, soms 2,67 ms. Ondersteunt het apparaat geen IAudioClient3, dan valt het terug op `IAudioClient` met de standaardperiode.
- Formaatomzetting: vraag `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` aan. Downmixen naar mono gebeurt intern. Een apparaatperiode van 10 ms wordt opgedeeld in 10 frames van 1 ms.
- Lage-latency modus: exclusive mode met het kleinste ondersteunde formaat en de kleinste periode. Lukt dat niet (bijvoorbeeld `AUDCLNT_E_DEVICE_IN_USE` omdat Discord de mic heeft, of het formaat wordt niet ondersteund), dan valt het terug op shared mode met een tray-melding.
- Streamcategorie: `AudioCategory_GameChat`, niet `Communications`. Zo voorkomen we dat Windows de game-audio 80% zachter zet.

**Render**
- Dezelfde regels voor shared en exclusive mode als bij capture. Upmix van mono naar het kanaalformaat van het apparaat.
- Piepjes bij mute/unmute worden lokaal in de render-stream gemixt en dus niet verstuurd.

**Jitterbuffer & drift-compensatie** (geen kalibratie en niets opgeslagen: werkt met elke combinatie van headsets en past zich live aan na een wissel)
- De regelaar stuurt op het **dal**, de minimale vulling per venster van 0,5 s, en niet op de gemiddelde vulling. Het doel is `2 ms + min(capture-periode van de ander, eigen render-periode) + headroom`. De zender stuurt zijn capture-periode mee in elk audiopakket. De periodeterm dekt het "kruismoment" waarop een zender-burst en een render-event van volgorde wisselen. `headroom` groeit met de grootte van een eventuele underrun (netwerkjitter) en zakt daarna met 1 ms per 5 minuten.
- **Resampler:** cubic Hermite (Catmull-Rom), ~2 samples vertraging, zonder allocaties. De ratio wordt bijgestuurd door een PI-regelaar (KP=4, KI=0,1: kritisch gedempt, ~10 s inregeltijd), begrensd op ±1000 ppm (±1,7 cent, onhoorbaar).
- **Te veel buffer** (meer dan 5 ms boven het doel): hele frames overslaan, bij voorkeur op een stil moment.
- **Pakketverlies:** het laatste frame wordt herhaald met een fade-out over één frame, daarna volgt stilte, met een fade-in van 1 ms bij herstel. Te late en dubbele pakketten worden weggegooid. Een underrun geeft stilte zonder opnieuw te bufferen, zodat de stream verdergaat waar hij was.
- Gesimuleerd over 3 uur (±200 ppm, 10 ms↔10 ms en 5 ms↔2,67 ms, 1 ms jitter): 0 underruns, totale correctie gelijk aan de drift binnen ±1 ppm.

### Noise gate + slimme demping

1. **Ruisvloer** wordt continu en langzaam bijgehouden (minimumstatistiek over een venster van ~5 s). Er is geen eenmalige kalibratie.
2. **Gate-drempel** = ruisvloer + marge. De schuif "Gevoeligheid" verschuift die marge (±12 dB). Gebruik attack ~1 ms, hold ~150 ms en release ~50 ms om afgekapte woorden te voorkomen.
3. **Slimme demping (echo van de partner voorkomen):** zolang er spraak van de ander binnenkomt, schat de app hoeveel daarvan via de lucht in jouw mic lekt (`bleed_ratio`). Die waarde wordt geleerd in periodes waarin alleen de ander praat. De gate gaat dan pas open als het mic-niveau **≥ 8 dB boven** de voorspelde lekkage ligt. Jouw eigen stem vlak bij de mic haalt dat ruim. Haar stem op 1–2 m afstand haalt het niet.
   - Het referentieniveau van de inkomende stem komt van de RX-kant via een atomic. Dat kost ~0 ms extra latency.

### Netwerk

- **Eén vaste UDP-poort: 47820** voor discovery, control en audio. Dat maakt de firewallregel simpel.
- **Discovery:** een broadcast elke 1 s naar `255.255.255.255:47820` en naar de subnet-broadcast. De inhoud is alleen `magic | versie | fingerprint van de eigen publieke sleutel`. Pc-namen of gebruikersnamen gaan niet in plaintext over het netwerk.
- Pc's die niet gekoppeld zijn worden **genegeerd**, behalve tijdens een actieve "Koppelen…"-sessie van 60 s. Zo kan een derde apparaat op het netwerk geen koppelverzoeken spammen.
- **Liveness:** elke 1 s een keepalive. Komt er 3 s niets binnen, dan is de verbinding weg (grijs icoon) en wordt de discovery hervat.
- Bij `WM_POWERBROADCAST` (resume) of een adreswijziging (`NotifyIpInterfaceChange`) worden de sockets opnieuw gebonden en wordt er een nieuwe handshake gedaan.

**Pakketformaat**
```
| ver u8 | type u8 | counter u64 (nonce) | ciphertext ... | Poly1305 tag 16 B |
type: 0x01 discovery (plain) · 0x02 handshake · 0x03 audio · 0x04 keepalive/control
```

### Beveiliging (Security Considerations)

- **Identiteit:** elke installatie heeft een statisch X25519-sleutelpaar, opgeslagen in `%APPDATA%\LocalVoice\identity.key`. Het bestand wordt beschermd met DPAPI (gebonden aan de Windows-gebruiker).
- **Koppelen:** gebruikt een Noise-handshake `XX` (crate `snow`). De **4-cijferige code** wordt afgeleid van de handshake-hash en dient alleen als SAS (short authentication string) om de handshake te controleren. De code wordt nooit als sleutel gebruikt. Een man-in-the-middle heeft daardoor maar 1 op 10.000 kans per poging, en elke poging vraagt een zichtbare bevestiging. Na bevestiging aan beide kanten wordt de publieke sleutel van de ander opgeslagen.
- **Sessie:** een Noise-handshake `KK` tussen de gekoppelde statische sleutels, met verse ephemeral-sleutels voor elke verbinding. Elke sessie en elke richting krijgt een eigen sleutel, zodat er nooit nonce-hergebruik is, ook niet na een herstart.
- **Transport:** ChaCha20-Poly1305 (AEAD) met een expliciete 64-bit-teller als nonce (`snow` `StatelessTransportState`). Een **replay-venster** van 64 pakketten vangt ook herordening op.
- **Ontkoppelen:** het instellingenvenster heeft een knop "Koppeling vergeten" die de opgeslagen sleutel van de ander verwijdert.
- **Data-retentie:** er wordt geen audio opgeslagen. De configuratie bevat alleen instellingen en de publieke sleutel van de ander.

### Firewall

- De eerste start toont de standaardprompt van Windows.
- Als er 10 s na het starten geen enkel discovery-pakket binnenkomt, toont de tray een oranje icoon met de melding *"Andere pc niet gevonden — mogelijk blokkeert de firewall LocalVoice (netwerkprofiel 'Openbaar')"* en de knop **"Firewall-regel toevoegen"**. Die knop vraagt via UAC om beheerdersrechten en voert dit uit: `netsh advfirewall firewall add rule name="LocalVoice" dir=in action=allow protocol=UDP localport=47820 profile=any`.
- De regel is gebonden aan de poort en niet aan het pad naar de `.exe`. Zo blijft hij werken als je de portable exe verplaatst of bijwerkt.

### Apparaten wisselen

- Registreer `IMMNotificationClient`. Bij `OnDefaultDeviceChanged` (rol **eConsole**) of `OnDeviceStateChanged` worden capture en render stil opnieuw geopend op het nieuwe standaardapparaat.
- Geeft WASAPI `AUDCLNT_E_DEVICE_INVALIDATED`, dan worden de streams opnieuw geopend (maximaal 1× per seconde). Tot dat lukt is het icoon oranje.
- Heeft de gebruiker een vast apparaat gekozen en verdwijnt dat apparaat, dan valt het tijdelijk terug op het standaardapparaat met een melding.

### Sneltoets

- Alleen `RegisterHotKey`, **geen** low-level keyboard hook. Zo zijn er geen problemen met anti-cheat en geen problemen met UIPI.
- Is de combinatie al bezet, bijvoorbeeld door Discord of een overlay, dan verschijnt een melding in het tray-menu en kun je in de instellingen een andere combinatie kiezen.

### Configuratie & opslag
`%APPDATA%\LocalVoice\`
- `config.toml`: volume, gevoeligheid, apparaten, lage-latency modus, sneltoets, gekoppelde peer (publieke sleutel en weergavenaam)
- `identity.key`: met DPAPI versleutelde privésleutel
- `localvoice.log`: roterend, maximaal 1 MB. Er wordt alleen geschreven vanuit de control- en main-thread.

Autostart werkt via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Daar zijn geen beheerdersrechten voor nodig.

---

## Latency-budget (doel)

| Stap | Shared mode | Lage-latency modus |
|---|---|---|
| Capture-periode | 3–10 ms | ~3 ms |
| Gate/packetizen | <0,1 ms | <0,1 ms |
| Versleutelen + netwerk (bekabeld, zelfde switch) | <0,5 ms | <0,5 ms |
| Jitterbuffer | 10–15 ms | ~5 ms |
| Render-periode | 3–10 ms | ~3 ms |
| **Totaal mond → oor** | **~20–30 ms** | **~10 ms** |

Ter vergelijking: geluid door de lucht doet ~3 ms over 1 m. Onder ~30 ms ervaren mensen een gesprek als "direct".

---

## Edge Cases

| Situatie | Gedrag |
|---|---|
| Eén pc staat uit | Grijs icoon, de app blijft zoeken. Geen meldingen |
| Pc gaat naar slaapstand of hervat | Sockets opnieuw binden, nieuwe handshake. Binnen ~2 s weer verbonden |
| IP-adres verandert (DHCP) | Discovery vindt de nieuwe pc. De sessie is gekoppeld aan de sleutel, niet aan het IP |
| Headset losgetrokken | Oranje icoon, daarna automatisch naar het nieuwe standaardapparaat |
| Discord bezet de mic terwijl lage-latency modus aan staat | Terugval naar shared mode met een melding |
| Iemand praat tijdens het opstarten | Geen probleem, want de ruisvloer wordt continu bijgehouden |
| Derde pc met LocalVoice op het netwerk | Wordt genegeerd, behalve tijdens een koppelsessie |
| Koppelen terwijl een andere pc al gekoppeld is | De nieuwe koppeling vervangt de oude, na bevestiging ("Bestaande koppeling met X vervangen?") |
| Twee apps starten tegelijk op dezelfde pc | Een mutex weigert de tweede instantie en geeft focus aan de eerste |
| Pakketverlies of burst | Concealment met fade, daarna stilte, crossfade bij herstel |
| Klokdrift van de geluidskaarten | Wordt opgevangen door de resampler (±500 ppm) |
| Formaat van het apparaat is 44,1 kHz, stereo of float | Omzetting via WASAPI autoconvert, of intern |
| SmartScreen-waarschuwing bij een niet-ondertekende exe | Uitleg in de README ("Meer info → Toch uitvoeren") |

---

## Testing Strategy

Audio is in CI niet echt te testen. Daarom werken we in twee lagen:

**Geautomatiseerd (GitHub Actions, `windows-latest`, msvc)**
- Unit tests:
  - parsen en serialiseren van pakketten
  - replay-venster
  - jitterbuffer, met gesimuleerde jitter, verlies en herordening
  - PI-regelaar van de resampler met gesimuleerde drift van ±200 ppm over 3 uur sim-tijd. De buffer mag daarbij niet leeg- of vollopen
  - gate en slimme demping op synthetische signalen
  - Noise-handshake en SAS-afleiding
  - parsen van de configuratie
- Integratietest: twee instanties in één proces via loopback-UDP met een nep-audiobackend. Controleert de end-to-end bitstroom, de versleuteling en dat de verbinding na het "doden" van een socket weer opgebouwd wordt.
- `cargo clippy -D warnings` en `cargo fmt --check`.
- De release-build wordt geüpload als artifact (`LocalVoice.exe`).

**Handmatig (testprotocol per milestone, door jou op beide pc's)**
- Latency meten met de loopback-meting in Statistieken. Ook met een clap-test: klap met beide headsets naast één mic en neem op.
- Een sessie van 3 uur gamen. Verwacht: geen tikjes, en een stabiele latency-waarde in Statistieken.
- Headset loskoppelen en weer insteken, slaapstand en hervatten, router herstarten.
- Testen of je de partner-echo hoort, met de headsets op ~1 m afstand.

---

## Tech Stack

| Onderdeel | Keuze |
|---|---|
| Taal | Rust (stable), target `x86_64-pc-windows-msvc` |
| Audio | `wasapi` crate, of direct `windows` crate voor IAudioClient3 en AudioClientProperties als `wasapi` die niet aanbiedt |
| Resampling | eigen cubic Hermite (zie D24) |
| Ringbuffers | `rtrb` (lock-free SPSC) |
| Crypto | `snow` (Noise XX/KK, 25519, ChaChaPoly, BLAKE2s) |
| Tray / hotkey | `tray-icon`, `global-hotkey` |
| Instellingen-UI | `egui` / `eframe`, verborgen venster dat alleen op verzoek verschijnt |
| Config | `serde` en `toml` |
| Autostart | `HKCU\...\Run` via de `windows` crate of `auto-launch` |
| CI | GitHub Actions `windows-latest` |

---

## Decisions Log

| ID | Topic | Decision | Rationale | Source | Date |
|---|---|---|---|---|---|
| D1 | Build vs. buy | Zelf bouwen in plaats van SonoBus/VBAN/Mumble | Leerproject, en radicaal simpel zonder zeeën aan opties | Interview | 2026-11-17 |
| D2 | Platform | Alleen Windows 10/11 | Beide pc's draaien Windows. Gericht op WASAPI, geen cross-platform laag nodig | Interview | 2026-11-17 |
| D3 | Netwerk | Beide pc's bekabeld | Jitter <1 ms, minimale buffer mogelijk | Interview | 2026-11-17 |
| D4 | Mic-deling | Shared mode standaard, exclusive als optie "Lage-latency modus" | Discord moet de mic houden. Pushback ("een knop die je nooit gebruikt") is gegeven. De gebruiker wil exclusive voor sessies zonder Discord | Interview | 2026-11-17 |
| D5 | Taal | Rust, `wasapi`-crate (niet cpal), één portable exe | Geen GC in de audio-thread, exclusive mode mogelijk. De gebruiker programmeert niet zelf en laat de keuze aan Claude | Interview | 2026-11-17 |
| D6 | Discovery | Automatisch via UDP-broadcast | Nul configuratie | Interview | 2026-11-17 |
| D7 | Beveiliging | Eenmalig koppelen met 4-cijferige code, daarna versleuteld | Mic-audio is gevoelig. Voorkomt dat elk apparaat op het netwerk meeluistert | Interview | 2026-11-17 |
| D8 | UI | Tray-icoon en globale mute-sneltoets. Rechtsklik voor instellingen | Minimaal, werkt tijdens fullscreen gamen | Interview | 2026-11-17 |
| D9 | Overspraak | Noise gate met automatische drempel en één schuif voor gevoeligheid | Kost ~0 ms latency. Hoe gevoelig de mics zijn is onbekend, dus een handmatige correctie | Interview | 2026-11-17 |
| D10 | Codec | Geen codec: PCM 48 kHz/16-bit/mono, frames van 1 ms (eerst 5 ms; 1 ms scheelt ~2 ms bij 3 ms-apparaten, zie `docs/latency-research.md`) | 0 ms codec-delay, ~770 kbit/s is triviaal op ethernet | Interview | 2026-11-17 |
| D11 | Apparaat | Volgt de Windows-standaard (eConsole), te overschrijven in de instellingen | Nul configuratie, sluit aan bij de GameChat-categorie | Interview | 2026-11-17 |
| D12 | Installatie | Portable exe met vinkje "Starten met Windows" | Geen installer nodig. Verbindt automatisch zodra beide pc's aan staan | Interview | 2026-11-17 |
| D13 | Ducking | Streamcategorie GameChat in plaats van Communications | Voorkomt dat Windows de game-audio 80% zachter zet | Interview | 2026-11-17 |
| D14 | Klokdrift | Adaptieve resampler met PI-regelaar op de buffervulling, plus noodreset | Twee kristallen lopen 20–100 ppm uit elkaar. Een vaste buffer gaat binnen enkele minuten mis | Red Team | 2026-11-17 |
| D15 | Partner-echo | Slimme demping: gate opent pas ≥8 dB boven de geschatte lekkage van de partnerstem | Een gate op alleen niveau kan stemmen in dezelfde kamer niet onderscheiden | Red Team | 2026-11-17 |
| D16 | Crypto | Noise XX koppelen met 4 cijfers als SAS, Noise KK per sessie, ChaCha20-Poly1305, teller-nonce met replay-venster | Een sleutel uit 4 cijfers is offline te kraken. Zonder MAC kan audio gemanipuleerd worden. Een nonce mag nooit hergebruikt worden | Red Team | 2026-11-17 |
| D17 | Firewall | Vaste poort 47820. Na 10 s zonder discovery een melding plus een knop "Firewall-regel toevoegen" (UAC) | Het profiel "Openbaar" blokkeert stilletjes. Een regel per poort overleeft het verplaatsen van de exe | Red Team | 2026-11-17 |
| D18 | Device hot-swap | `IMMNotificationClient`, streams stil opnieuw openen. Na resume of IP-wissel opnieuw verbinden | Zonder dit is er stilte tot de app herstart | Red Team | 2026-11-17 |
| D19 | Buffergrootte | Adaptief op basis van de werkelijke apparaatperiodes, met autoconvert van het formaat | Veel headsets ondersteunen in shared mode alleen 10 ms en 44,1 kHz/stereo/float | Red Team | 2026-11-17 |
| D20 | Threads | MMCSS "Pro Audio", lock-free SPSC, geen allocaties of locks in het audiopad | De game-load op beide pc's zou anders de audio verdringen | Red Team | 2026-11-17 |
| D21 | Mute-feedback | Kort lokaal piepje bij mute en unmute. Alleen `RegisterHotKey` | Het tray-icoon is onzichtbaar in fullscreen. Een low-level hook botst met anti-cheat en UIPI | Red Team | 2026-11-17 |
| D22 | Ruisvloer | Continu en langzaam bijhouden in plaats van eenmalig kalibreren | Praten tijdens het opstarten zou de drempel anders de hele sessie verkeerd zetten | Red Team | 2026-11-17 |
| D23 | Build | Native build op GitHub Actions `windows-latest` (msvc). Code-signing voorlopig niet | Vermijdt eigenaardigheden van de cross-linker. De SmartScreen-waarschuwing wordt uitgelegd in de README | Red Team | 2026-11-17 |
| D24 | Resampler | Eigen cubic-Hermite-resampler in plaats van `rubato` | Continu variabele ratio zonder allocaties of extra blokvertraging, ~2 samples latency. Voor spraak ruim voldoende kwaliteit | Interview | 2026-11-17 |
| D25 | Buffer-doel | Regelen op de dal-vulling met doel `2 ms + min(periode ander, eigen periode) + adaptieve headroom`. De zender stuurt zijn capture-periode mee | Geen kalibratie per headset nodig (eis van de gebruiker: verschillende headsets). De simulatie liet zien dat een vast doel van 2 ms bij gelijke periodes (10↔10 ms) elke ~50 s een underrun gaf | Interview | 2026-11-17 |
| D26 | Verzenden | Direct vanuit de capture-thread (blocking UDP-send) in plaats van een aparte TX-thread | Een send op LAN kost ≈ 10 µs, een extra thread voegt alleen een wachtrij-hop toe. De gekloonde socket mag niet non-blocking zijn, want hij deelt de OS-socket met RX | Interview | 2026-11-17 |
| D27 | Koppelcode | Initiator legt zich vooraf vast met een commitment (hash van eigen sleutel + nonce in bericht 1, nonce pas in bericht 3) | Zonder commitment kan een aanvaller offline sleutels zoeken tot de 4-cijferige codes gelijk zijn; met commitment is de kans echt 1 op 10.000 | Interview | 2026-11-17 |
| D28 | Pakkettype | Na ontsleutelen exacte lengte per type controleren; audio-volgnummer zit ín de versleutelde payload | Het type-byte in de header is niet geauthenticeerd (snow heeft geen associated data); de header-teller is de nonce en wordt gedeeld met keepalives | Interview | 2026-11-17 |
| D29 | Testharnas | Twee volledige engines in één proces met gesimuleerde geluidskaarten (eigen klok/periode), netwerk-emulator en echte UDP; analyse van latency, tikjes en gaten; draait in CI | Hele keten automatisch testbaar zonder hardware; vond meerdere echte bugs (opstart-headroom, skip midden in toon) | Interview | 2026-11-17 |
| D30 | Diagnosemodus | `--console` draait dezelfde engine zonder UI | Testen op echte pc's kan zonder dat de tray-UI al bewezen werkt | Interview | 2026-11-17 |
| D31 | Buffer-doel (herzien) | Doel = `2 × 2 ms + min(periode ander, eigen periode) + headroom`; na een underrun stijgt headroom met max. één frame; bij een dal < 2 ms wordt op een stil moment 5 ms stilte ingevoegd; regelaar en weggooien sturen op het laagste dal van de laatste 2 s; primen op doel + één zender-blok | Zelftest op de pc van de gebruiker (zeer nauwkeurige timers) liet zien dat het kruismoment een render-event plus de wachtrij-marge kost: met één marge liep de buffer leeg en schoot het doel daarna naar 32 ms | Interview | 2026-11-17 |
| D32 | Twee executables | `LocalVoice.exe` (GUI-subsystem, tray) en `LocalVoiceCli.exe` (console) uit dezelfde code | Tray-app zonder consolevenster, en diagnosemodi waar PowerShell gewoon op wacht | Interview | 2026-11-17 |
| D33 | Diagnose | Logbestand (control-thread vergelijkt tellers, nooit vanuit audio-threads), knop "Statistieken kopiëren", knop "Logmap openen" | Gebruiker test op eigen hardware; logs en statistieken moeten zonder moeite te delen zijn | Interview | 2026-11-17 |
| D34 | Fixes uit eerste veldtest | Audio-volgnummer loopt door over audio-herstarts; gate-toestand blijft bewaard; achterstand bij (her)start wordt weggegooid; bijna-lege dip verhoogt headroom 1 ms; koppelen herstart na 1 s zonder antwoord en herhaalt bericht 3; audio alleen herstarten bij events over het gebruikte apparaat | Logs van beide pc's: na herstart zag de ander "te laat ×20" + underruns; dal 88 ms na herstart; 3 herstarts in 7 s; koppelen bleef één keer hangen | Interview | 2026-11-17 |
| D35 | Instellingen op afstand (M9) | Versleutelde control-berichten (marker `LVC1`, TOML, ≤1200 B) over de bestaande sessie: status elke 1 s, apparaatlijst bij verbinden/wijziging/elke 15 s, wijzigingen alleen als het vinkje "Andere pc mag mijn instellingen wijzigen" (standaard aan) op de ontvangende pc aan staat; de UI daar past ze toe als lokale wijziging (opgeslagen + melding). Instelbaar: volume, gevoeligheid, apparaten, lage-latency modus; statistieken read-only; geen meeluisteren | Gebruiker wil instellingen van zijn minder technische partner regelen; marker + lengte voorkomen dat een herlabeld audiopakket als commando telt; oude versies negeren de berichten | Interview | 2026-11-17 |
| D36 | Latency-verlaging (onderzoek) | Protocol v2: audioframes van 1 ms i.p.v. 5 ms (~1,4 Mbit/s per richting; beide pc's tegelijk updaten). Buffer-doel = `1 ms jitterreserve + gemeten render-wachtrijmarge (0–2 ms; 0,5 ms bij apparaten die per periode trekken, 0 bij exclusive) + min(periodes) + headroom` (vervangt de vaste `2 × 2 ms` uit D31). Net-thread onder MMCSS "Pro Audio". Exclusive mode probeert eerst het eigen apparaatformaat en packed 24-bit; log toont de engine-periodes en waarom exclusive/IAudioClient3 faalde. Deterministisch latency-model (`--model`) naast het harnas. Zie `docs/latency-research.md` | Model: −6,6 ms per richting op de opstelling van de gebruiker; harnas bevestigt de richting. Grootste resterende post: Nova 5-uitvoer in gedeelde modus op 10 ms (~25 ms) | Interview | 2026-11-17 |
| D37 | UX-scan stap 1: eerlijkheid | Beacon van een ander protocol → status "Andere pc heeft een oudere/nieuwere versie … zet op beide pc's dezelfde versie" (i.p.v. eeuwig zoeken); build-id `versie+commit` in venster, log en statusbericht naar de andere pc (waarschuwing bij verschil). Latency-getal heet "Vertraging netwerk + buffer" / "(N ms + headsets)" met uitleg dat headsets, radio en Windows-engine ontbreken. Exclusive-waarschuwing noemt ook het wegvallen van game-/Discord-geluid | Gebruiker ervoer "niets verbeterd" terwijl het getal alleen het LocalVoice-deel was; één pc bijwerken liet de app zonder uitleg zoeken | Interview | 2026-11-18 |
| D38 | UX-scan stap 2: Windows-performance | Proces meldt zich af voor power throttling (EcoQoS: uitvoersnelheid + timerresolutie); netwerkthread zet de socket-timeout alleen bij wijziging en kopieert pakketten niet meer | Tray-app zonder venster is precies wat Windows 11 afknijpt (lagere klok, E-cores) | Interview | 2026-11-18 |
| D39 | UX-scan stap 3: ruis | "Bromfilter": 2e-orde Butterworth high-pass 90 Hz vóór de gate, instelling `high_pass` standaard **aan** (ook op afstand). Microfoonniveau-meter (piek per 100 ms, drempel- en ruisvloer-streep) lokaal en voor de andere pc (10×/s zolang die sectie open is, via `watch_levels`/`levels`). Ruisonderdrukking (RNNoise, ~10 ms) alleen later als experiment | Gebruiker hoorde "vlagen achtergrondgeluid"; gevoeligheid instellen zonder meter was gokken, zeker op afstand | Interview | 2026-11-18 |
| D40 | Ontbrekende geluidsapparaten | Geen microfoon of koptelefoon bij het starten is geen fatale fout: de app blijft draaien, meldt het in het venster en probeert het 1×/s opnieuw. Een tweede start opent het venster van de draaiende app | Een draadloze headset staat bij het inloggen vaak nog uit; dan verdween de app | Drift Accepted | 2026-12-23 |
| D41 | Gate: overspraak schatten | Verhouding overspraak = 30%-kwantiel (was mediaan) van de laatste metingen; het ontvangen niveau voor de demping wordt vóór de volumeschuif gemeten | Gesimuleerd: als beiden tegelijk praten valt 7 % i.p.v. 36 % van de eigen stem weg. Prijs: na dichterbij gaan zitten duurt het bijstellen ~5 s i.p.v. ~3 s | Drift Accepted | 2026-12-23 |
| D42 | Namen en melding | De pc-naam gaat (versleuteld) mee in de statusberichten en wordt bij de koppeling bewaard; het venster toont "De ander heeft de microfoon gedempt" | Een vingerafdruk zegt niemand iets; stilte door mute was niet van een storing te onderscheiden | Drift Accepted | 2026-12-23 |
| D43 | Beacons op elk netwerk | Beacons gaan naar het broadcast-adres van elke actieve IPv4-interface, niet alleen 255.255.255.255. Een lopende sessie blijft op haar adres zolang dat werkt | Met een VPN of virtuele adapter als standaardroute vonden de pc's elkaar nooit | Drift Accepted | 2026-12-23 |
| D44 | Herhaalde handshake | Een nieuwe sessie vervangt de lopende pas na haar eerste geldige pakket; tot dan blijft de oude spelen | Een opgenomen en opnieuw verstuurde handshake kon het gesprek onderbreken | Drift Accepted | 2026-12-23 |
| D45 | Venster in drie pagina's | Basis / Andere pc / Geavanceerd, 540×640; sneltoets instellen door hem in te drukken; muteknop en "Starten met Windows" in het venster; oranje alleen voor echte waarschuwingen | Eén lange pagina paste bij 150 % schaal niet op een 1080p-scherm en was te veel voor wie alleen wil praten | Drift Accepted | 2026-12-23 |
| D46 | Automatisch vergelijken | Eén knop probeert op deze pc de kansrijke experimenten na elkaar; de andere pc meet telkens de rondetijd (`MeasureAsk`/`MeasureResult`, alleen met zijn vinkje "op afstand"). Eerste stand wordt aan het eind herhaald; alleen winst groter dan dat verschil telt. Niets wordt bewaard zonder klik | Het handmatige protocol kostte 30 minuten en is nooit uitgevoerd | Drift Accepted | 2026-12-23 |
| D47 | Icoon, versie-info en manifest | `build.rs` schrijft zelf een `.res` (geen extra crate): eigen icoon, versie-info, manifest met PerMonitorV2-DPI en Common Controls v6 | Vaag tray-icoon bij 125–150 % schaal, kaal exe-icoon, versie niet te zien in Verkenner | Drift Accepted | 2026-12-23 |
| D48 | Crash of mislukte start | Een panic in een thread wordt gelogd en start de app opnieuw (alleen na ≥ 60 s draaien, anders een melding); een startfout geeft een melding; bezette UDP-poort: eerst 5 s wachten | De app heeft geen console: fouten waren onzichtbaar, en een dode thread liet het icoon groen terwijl niemand iets hoorde | Drift Accepted | 2026-12-23 |
| D49 | Ruis tijdens spraak | Experiment `noise_expander`: dynamische equalizer met 10 banden op de microfoon, elke band max. 12 dB zachter zolang er alleen constante ruis in zit. Standaard uit | RNNoise kost 10 ms; dit 0,02 ms. Simulatie: ruis tussen woorden 5–9 dB zachter, stem −0,1 dB. Helpt niet tegen toetsenbord | Drift Accepted | 2026-12-23 |
| D50 | "Hoor jezelf" | Knop op Basis: 20 s lang de eigen microfoon ná gate en filters in de eigen koptelefoon, ook zonder verbinding | Gevoeligheid en filters instellen kon alleen met de ander erbij | Drift Accepted | 2026-12-23 |
| D51 | Volume boven 100 % | Begrenzer zonder vertraging: een schreeuw wordt zachter i.p.v. afgekapt | Gemeten bij 200 %: vervorming 0,3 % i.p.v. 8 % | Drift Accepted | 2026-12-23 |
| D52 | Eerste start en geblokkeerde microfoon | Zolang er niet gekoppeld is opent het venster vanzelf. Weigert Windows de microfoon (privacy), dan zegt het venster dat, met een knop naar die instelling | Een nieuw tray-icoon is meestal verstopt; "is de headset aangesloten?" hielp hier niet | Drift Accepted | 2026-12-23 |
| D53 | Samenvatting per gesprek | Bij het verbreken, afsluiten of wisselen van experimenten één logregel "Gesprek: duur, vertraging gem./min-max, haperingen per uur, experimenten"; ook in het venster | Een avond met andere instellingen was niet te vergelijken | Drift Accepted | 2026-12-23 |
| D54 | Versie-id van CI | De commit van de branch, ook bij pull-request-builds | De twee CI-builds van dezelfde code kregen verschillende ids en waarschuwden voor elkaar | Drift Accepted | 2026-12-23 |
| D55 | Voorspelling van `stat_headroom` | Schaduwberekening tijdens elk gesprek; uitkomst (ms sneller, extra tikjes) in log en venster | Of dat experiment loont hangt af van hoe vaak de eigen headset hapert; dat kan geen simulatie zeggen. In het model komt de voorspelling uit | Drift Accepted | 2026-12-23 |
| D56 | Experiment `conceal_pitch` ("Tikjes wegwerken") | Een gat in de stem vullen door de laatste toonperiode te herhalen (als G.711 Appendix I), na 10 ms uitfaden, 3 ms overvloeien bij terugkeer. Standaard uit | Nagebootste spraak, 51 gaten: klankverschil rond een gat 10,7 dB tegen 48,8 dB met stilte; gewone spraak zonder gaten 11,0 dB. Maakt een kleinere reserve (`stat_headroom`) draaglijk | Drift Accepted | 2026-12-23 |
| D57 | Geen extra stilte na een underrun (bugfix, standaardgedrag) | De stilte die de underrun zelf speelde heeft de buffer al bijgevuld | Model: evenveel vertraging en onderbrekingen, 62 % minder ingevoegde stilte | Drift Accepted | 2026-12-23 |
| D58 | Experiment `lean_reserve` ("Tikjes wegwerken + kleine reserve") | Reserve = op-tien-na-grootste tekort van de laatste 5 min, geen vaste marge voor gekruiste blokken, gaten opvullen, regelaar negeert losse dips. Standaard uit. Voorspelling zoals D55 | Model voor deze pc's: 2-3 ms minder vertraging zonder haperingen, 5-12 ms minder bij een haperende draadloze microfoon, tegen 0-111 opgevulde gaten per uur | Drift Accepted | 2026-12-23 |
| D59 | Logtijden | Op Windows lokale tijd i.p.v. UTC | "Dat tikje om kwart over negen" was niet terug te vinden | Drift Accepted | 2026-12-23 |
| D60 | Klokregelaar (standaardgedrag) | Stuurt op de op-twee-na-laagste vulling van 2 s i.p.v. de laagste, voor zover de headroom de dip dekt. Experiment `robust_trough` vervalt | De regelaar liep bij regelmatige dips weg naar -1000 ppm en gooide zijn eigen extra geluid weg. Model: 1,7-2,5 ms sneller, 99%-grens 2-8 ms lager. Keerzijde: bij haperingen boven 20 ms meer tikjes (37 → 69 per uur) | Drift Accepted | 2026-12-23 |
| D61 | Achterstand in de buffer (standaardgedrag) | Meer dan 20 ms te veel gedurende 0,5 s: direct weg, uiterlijk na nog 0,5 s ook midden in een woord | Na een hapering bleef de vertraging 2-4 s te hoog | Drift Accepted | 2026-12-23 |
| D62 | Begin van een onderbreking (standaardgedrag) | Laatste frame achterstevoren uitdoven; overgang van 1 ms bij weggegooide frames | De sprong aan het begin was zelf een tik: 10574 → 314 in de test | Drift Accepted | 2026-12-23 |
| D63 | Dempen en volume | Overgang over 1 ms (dempen) of één blok (volumeschuif) in plaats van een stap | Dempen midden in een woord gaf een tik bij de ander | Drift Accepted | 2026-12-23 |
| D64 | Advies na een gesprek | Knop "Probeer …" onder Geavanceerd als het gesprek (vanaf 2 min) volgens de voorspelling 1,5 ms of meer sneller had gekund | De voorspelling stond alleen als tekst in de statistieken, je moest zelf de goede schakelaar zoeken | Drift Accepted | 2026-12-23 |
| D65 | Experiment `short_clicks` ("Toetsenbord en muis minder horen") | Tot de microfoon recent 40 ms boven de drempel was: 10 ms hold i.p.v. 150, 15 ms release, fade-in 10 ms i.p.v. 1. Standaard uit, geen vertraging | Met 13 opgenomen toetsenborden/muizen stond de gate bij alleen tikken 83-89 % van de tijd open: een vlaag kamergeluid per toets. Nu 15-49 %, de klik 2-8 dB zachter, 0,1-0,3 % van de stukjes spraak meer dan 6 dB zachter | Drift Accepted | 2026-12-23 |
| D66 | Tellen waar het hapert | `src/stalls.rs`: per gesprek hoe vaak microfoon, koptelefoon en binnenkomende pakketten meer dan 3 ms te laat waren, met de langste. In log, venster en Statistieken kopiëren | Haperingen waren tot nu toe alleen aan het gevolg te zien; met de regels van beide pc's naast elkaar is de oorzaak aan te wijzen | Drift Accepted | 2026-12-23 |
| D67 | Onderbreking is geen jitter | 40 ms niets, of een sprong in de volgnummers: opnieuw vullen zoals bij het verbinden, zonder de reserve te verhogen. Een zender die zijn geluid herstart, slaat 640 nummers over (geen protocolwijziging) | Wijzigde de ene pc een instelling, dan kreeg de andere tot 20 ms extra vertraging die met 1 ms per 5 min zakte (model 4 → 22 ms, lab doel 18 → 31 ms) | Drift Accepted | 2026-12-23 |

---

## Dependency Graph & Implementation Order

```
M0 Skeleton + CI
 └─► M1 Lokale loopback (WASAPI capture→render, MMCSS, ringbuffers, latency-meting)
      └─► M2 Twee pc's, vast IP, onversleuteld (packetizer, jitterbuffer, drift-resampler, PLC)
           ├─► M3 Discovery + liveness + resume/IP-wissel
           │    └─► M4 Crypto: koppelen (XX + SAS) + sessies (KK) + AEAD/replay  ← vanaf hier geen onversleuteld pad meer
           │         └─► M5 Tray + sneltoets + piepjes + config + instellingenvenster
           │              ├─► M6 Noise gate + slimme demping
           │              ├─► M7 Device hot-swap + firewall-helper
           │              └─► M8 Lage-latency modus (exclusive) + autostart + release
           └─► (Statistieken-paneel groeit mee vanaf M1)
```

| # | Milestone | Klaar wanneer |
|---|---|---|
| M0 | Cargo-workspace, CI op `windows-latest`, exe als artifact | CI groen, de exe start en stopt |
| M1 | Lokale loopback van mic naar headset op één pc | Je hoort jezelf. Gemeten loopback-latency ≤15 ms in shared mode |
| M2 | Audio tussen twee pc's via een handmatig IP (debug-flag) | 3 uur zonder tikjes, stabiele buffervulling. Unit tests voor drift groen |
| M3 | Automatisch vinden en opnieuw verbinden | Verbinden binnen 1 s na het starten. Herstel na slaapstand of router-reboot |
| M4 | Koppelen en versleuteling | Codes komen overeen. Een niet-gekoppelde derde instantie wordt genegeerd. Het onversleutelde pad is verwijderd |
| M5 | Tray-UX compleet | Mute-sneltoets met piepje werkt in een fullscreen game. Instellingen worden bewaard |
| M6 | Gate en slimme demping | Op 1 m afstand hoort de partner geen eigen echo. Woorden worden niet afgekapt |
| M7 | Robuustheid | Headset-wissel is stil hersteld. De firewallmelding verschijnt bij profiel "Openbaar" en de fix-knop werkt |
| M8 | Lage-latency modus, autostart, v1.0 | Exclusive geeft ~10 ms met terugval bij Discord. Autostart werkt. GitHub-release |
