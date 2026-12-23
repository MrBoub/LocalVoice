# Latency-onderzoek: van "beter dan Discord" naar "direct"

Datum: 2026-11-17 · Uitgangspunt: veldtest op de twee pc's van de gebruiker · Branch met prototypes: zie de commits onder [Prototypes](#prototypes-in-deze-branch).

## Samenvatting

| Richting | Oud (v1, 5 ms frames) | Nieuw (deze branch) | Winst | Grootste resterende post |
|---|---|---|---|---|
| PC2 → PC1 (3 ms mic → 3 ms exclusive) | 19,2 ms | **12,6 ms** | −6,6 ms (−34 %) | render-wachtrij (2 periodes ping-pong) + jitterbuffer |
| PC1 → PC2 (3 ms mic → 10 ms gedeeld), Windows-engine meegerekend | 44,3 ms | **37,7 ms** | −6,6 ms (−15 %) | de 10 ms shared-mode koptelefoon op PC2 (~25 ms) |

Mediaan mond→oor uit het deterministische latency-model (5 seeds × 600 s, zie [Meetmethode](#meetmethode)), zónder AD/DA-converters, USB en de draadloze radio van de headsets. Die laatste drie tellen aan beide kanten nog op bij elk getal hier.

Drie conclusies:

1. **De grootste winst zit in PC2's koptelefoon.** Zolang de Arctis Nova 5 in shared mode op 10 ms draait, kost de weg PC1 → PC2 ongeveer 25 ms meer dan de omgekeerde richting. Exclusive mode (of een kleinere shared-mode periode) halveert die richting ruim. De code probeert nu ook het eigen formaat van het apparaat en 24-bit; de volgende log van PC2 vertelt waarom het tot nu toe mislukte.
2. **De software-buffering zelf is ~6,6 ms per richting omlaag gegaan** door vier kleine, onafhankelijke wijzigingen: 1 ms frames (−2 tot −3,6 ms), de render-wachtrijmarge meten i.p.v. aannemen (−1,5 tot −2 ms), 1 ms jitterreserve i.p.v. 2 ms (−1 ms) en een kleinere wachtrijmarge bij de Windows-engine (−1,5 ms, alleen PC2).
3. **De headroom na bijna-lege dips (4–10 ms in de logs) is een bewuste ruil**, geen bug: draadloze mics leveren af en toe met een gat van meerdere ms. Sneller laten zakken levert in het model weinig op (1–3,5 ms) tegen 4 tot 12 keer zoveel hoorbare underruns. Niet veranderd; wel een betere aanpak voorgesteld.

## Meetmethode

### Zelftest-harnas (echte tijd)

`LocalVoiceCli --selftest` draait twee volledige engines met gesimuleerde geluidskaarten, een netwerk-emulator en echte UDP. Nieuw is het scenario **"echte pc's: PC1 3 ms excl ↔ PC2 3 ms mic / 10 ms gedeeld"**: PC1 heeft mic en koptelefoon exclusive op 144 frames, PC2 een exclusive mic op 144 frames en een gedeelde koptelefoon op 480 frames, met +25 ppm en −15 ppm klokafwijking. Mic en koptelefoon van één headset delen een klok, omdat ze op dezelfde dongle zitten. De gesimuleerde kaart kent nu ook exclusive mode (`SimDevice::exclusive()`): elke event levert precies één periode, die één periode later speelt.

**Beperking:** deze container is een gedeelde VM. Threads worden hier 5 tot 34 ms te laat wakker, terwijl dat op de pc's van de gebruiker 0,6–1 ms is. Elke ruis-piek laat de headroom groeien, dus de harnas-getallen zijn hier vooral een regressietest (geen tikjes, geen gaten). Als meetinstrument voor milliseconden zijn ze te grof.

### Latency-model (gesimuleerde tijd, deterministisch)

`LocalVoiceCli --model` (code: `src/latency_model.rs`) speelt één richting na in gesimuleerde tijd, met een vaste random-seed:

```text
mic-klok ─► capture-events (periode, wake-up-vertraging, radio-gaten)
         ─► framing in FRAME_MS-frames (zelfde regel als de engine)
         ─► netwerk (vertraging + jitter, FIFO)
         ─► Playout (de échte jitterbuffer, regelaar en resampler)
         ─► RenderQueue (de échte wachtrij-regel) ─► apparaatklok
```

Het mic-signaal is een zaagtand: sample-waarde = sample-index mod 2¹⁶. Elk afgespeeld sample zegt dus precies welk mic-sample het is, en de latency wordt **per sample** gemeten. Samples die door fades of stilte-invoeging verminkt zijn, vallen eruit via een continuïteitscheck. Standaardinstellingen: wake-up-vertraging uniform 0–0,3 ms plus in 1 % van de gevallen nog 0–0,7 ms extra (zoals de pc's van de gebruiker), netwerk 0,2 ms + 0–0,1 ms jitter, 600 s per run waarvan 30 s opwarmen. Varianten:

* **+engine**: shared mode zoals de Windows audio-engine het doet. Die pakt elke periode precies één periode uit onze buffer en speelt die een periode later af. Zonder deze optie speelt het apparaat onze buffer continu af, zoals de harnas-kaart.
* **+radio**: draadloze mic. Gemiddeld elke 2 s een radio-gat van 0–15 ms, waarna alles in één burst binnenkomt.
* **+druk**: drukkere scheduler, met 0–0,6 ms vertraging plus 2 % pieken tot 1,5 ms.

Niet gemodelleerd zijn converters, USB, de radio van de headset (koptelefoonkant) en het endpoint-buffer van de driver. Dat zijn constanten die op beide versies even zwaar drukken.

## Latency-budget per stap

Getallen: model, mediaan over 5 seeds. "Oud" is de code vóór deze branch, "nieuw" is de laatste commit. De kolom "bron" verwijst naar de code.

### PC1 → PC2 (Arctis Pro Wireless-mic, 3 ms exclusive → Nova 5-koptelefoon, 10 ms gedeeld)

| Stap | Oud | Nieuw | Bron / toelichting |
|---|---|---|---|
| Mic: ADC + radio + USB (extern) | ? | ? | Niet meetbaar vanuit software. Draadloze 2,4 GHz-headsets zitten typisch op enkele tot ~15 ms; niet van ons |
| Wachten tot de capture-periode af is | 1,5 | 1,5 | Gemiddeld P/2 bij P = 3 ms (0–3 ms), plus wake-up 0,1–0,3 ms |
| Wachten tot een frame vol is | 2,0 | **0** | 5 ms frames uit 3 ms brokken: 0–2 ms extra wachten. Met 1 ms frames valt elke periode op een framegrens |
| *Zendwacht totaal (gemeten)* | *3,66* | *1,66* | `zendwacht` in het model |
| Versleutelen + UDP + switch | 0,25 | 0,25 | ChaCha20-Poly1305 over ~100 bytes ≈ µs; bedrade switch < 0,1 ms |
| Jitterbuffer, doel (dal) | 7,0 | **4,8** | Oud: 2·2 ms + min(3, 10) ms. Nieuw: 1 ms jitterreserve + gemeten wachtrijmarge (0–2 ms) + 3 ms |
| Jitterbuffer, gemiddelde vulling | 8,8 | 6,0 | De vulling zaagt tussen dal en dal + aanvoer; het dal is wat de regelaar stuurt |
| Headroom (na underruns/dips) | 0 | 0 | Zonder radio-gaten 0. In de veldlogs 4–10 ms, zie [Headroom](#f-headroom-en-dips-niet-veranderd) |
| Resampler (Catmull-Rom) | 0,04 | 0,04 | ~2 samples |
| Render-wachtrij (onze client-buffer) | 2–12 | 0,5–10,5 | Na elke event periode + marge: oud 10 + 2 ms, nieuw 10 + 0,5 ms bij een Windows-engine |
| Windows audio-engine | ~10 | ~10 | Eén engine-periode: de engine mixt een periode vooruit |
| Koptelefoon: USB + radio + DAC (extern) | ? | ? | |
| **Totaal software, continu apparaat** | **24,9** | **19,9** | Zoals het harnas het ziet |
| **Totaal software, met Windows-engine (+engine)** | **44,3** | **37,7** | Realistischer voor PC2 |

### PC2 → PC1 (Nova 5-mic, 3 ms exclusive → Arctis Pro Wireless-koptelefoon, 3 ms exclusive)

| Stap | Oud | Nieuw | Toelichting |
|---|---|---|---|
| Mic: ADC + radio + USB (extern) | ? | ? | |
| Capture-periode + framing (zendwacht) | 3,66 | 1,66 | Idem als hierboven |
| Netwerk | 0,25 | 0,25 | |
| Jitterbuffer, doel (dal) | 7,0 | **4,0** | Exclusive render vraagt altijd precies één periode, dus de wachtrijmarge is 0: 1 + 0 + 3 ms |
| Jitterbuffer, gemiddelde vulling | 9,55 | 4,9 | |
| Render-wachtrij (exclusive ping-pong) | 3–6 | 3–6 | Wat bij event n geschreven wordt, speelt vanaf event n+1. Gemiddeld ~1,5 periode |
| Koptelefoon (extern) | ? | ? | |
| **Totaal software** | **19,2** | **12,6** | |

Ter controle: de schatting in de engine-statistieken (`remote_period + avg_fill + queue`) kwam in de veldlog van PC1 op ~11–23 ms. Dat past bij de oude 19 ms plus de headroom van 4–10 ms die de logs na radio-dips lieten zien.

### Waarom PC1 → PC2 zo veel duurder is

Shared mode op 10 ms kost twee keer: de client-buffer (we schrijven per event een hele periode vooruit) en de engine (die mixt nog een periode vooruit in het endpoint-buffer). Samen ~20 ms, tegen ~4,5 ms voor de exclusive ping-pong op 3 ms. In het model scheelt dat **~25 ms** (37,7 tegen 12,6 ms) tussen de twee richtingen, met verder identieke instellingen. Geen enkele buffer-afstelling haalt dat in.

## Opties, gerangschikt op winst tegen risico

| # | Optie | Winst (model) | Risico | Status |
|---|---|---|---|---|
| A | PC2-koptelefoon in exclusive mode (of een shared-periode < 10 ms) | ~25 ms PC1→PC2 | Functioneel: zie hieronder | Diagnose + formaatfix in code, test op PC2 nodig |
| B | 1 ms frames i.p.v. 5 ms | 2–3,6 ms, beide richtingen | Laag. **Niet draad-compatibel** (protocol v2) | Gedaan |
| C | Wachtrijmarge in het buffer-doel meten i.p.v. aannemen | 1,5–2 ms | Laag | Gedaan |
| D | Jitterreserve 1 ms i.p.v. 2 ms | 1 ms | Middel: DPC-pieken > 1 ms | Gedaan (veldcheck) |
| E | Kleinere render-wachtrijmarge bij een Windows-engine | 1,5 ms (alleen PC2) | Middel: tik als de aanname niet klopt; herstelt zich | Gedaan (veldcheck) |
| H | Net-thread op MMCSS-prioriteit | 0 in rust; voorkomt jitter onder game-load | Laag | Gedaan |
| F | Headroom sneller laten zakken | 1–3,5 ms met radio-gaten | Hoog: 4–12× zoveel underruns | Niet gedaan, alternatief beschreven |
| G | Fase-bewuste jitterbuffer | ≤ ~1,5 ms gemiddeld bij 3 ms periodes | Hoog (complex) | Niet gedaan, analyse hieronder |
| J | Frames van variabele lengte | ~0 (na B) | Middel | Niet nodig |

### A. PC2's koptelefoon: exclusive of een kleinere shared-periode

Wat de code deed: exclusive probeert 8 vaste 48 kHz-formaten, namelijk mono/stereo × i16 / i32 / 24-in-32 / f32. Wat ontbrak:

* **Packed 24-bit (3-byte container).** Veel USB-headsets bieden in exclusive mode alleen 16-bit en/of 24-bit in 3 bytes aan (USB Audio Class subslot = 3). Als de Nova 5 alleen 24-bit-in-3 doet, faalde elke kandidaat. *Toegevoegd:* `SampleFormat::I24` plus kandidaten.
* **Het eigen formaat van het apparaat.** `PKEY_AudioEngine_DeviceFormat` is het formaat waarmee de Windows-engine zelf met de driver praat, en dus het formaat dat de driver zeker ondersteunt. *Toegevoegd:* dat formaat wordt als eerste geprobeerd als het 48 kHz is. Is het 44,1 of 96 kHz, dan past het niet in onze interne 48 kHz. Dat staat dan in de log, en de gebruiker kan in Geluidsinstellingen → Eigenschappen → Geavanceerd 48 kHz kiezen.
* **Diagnose.** De melding bij terugval bevat nu de technische reden (HRESULT, apparaatformaat), en de streambeschrijving bevat de shared-mode engine-periodes (standaard / fundamenteel / min / max / huidig). De volgende log van PC2 laat dus zien of het aan het formaat ligt, aan de periode, of aan een andere app.

Drie dingen om op PC2 te controleren, die geen code kan oplossen:

1. **Gebruikt een andere app het apparaat?** Exclusive render op een endpoint betekent dat *niets anders* erop kan afspelen: geen game-audio en geen Discord. Op PC1 werkt het waarschijnlijk omdat de Arctis Pro Wireless twee endpoints heeft (Game en Chat), waarbij LocalVoice de Chat-uitgang exclusief neemt. Heeft de Nova 5 maar één uitgang, dan is exclusive render tijdens het gamen geen optie, en blijft alleen een kleinere shared-periode over. De melding "Lage-latency modus niet beschikbaar: een andere app … gebruikt het apparaat" (`AUDCLNT_E_DEVICE_IN_USE`) wijst hierop.
2. **SteelSeries Sonar.** Is het gekozen uitvoerapparaat een virtueel Sonar-apparaat ("SteelSeries Sonar – Chat"), dan is exclusive onmogelijk. Sonar voegt bovendien zijn eigen verwerkingsbuffer toe, waarschijnlijk nog eens 10+ ms. Kies in LocalVoice dan het echte Nova 5-endpoint.
3. **Kan shared mode onder 10 ms?** `IAudioClient3` gaat alleen kleiner dan 10 ms als de driver dat ondersteunt (fundamentele periode < 480). De nieuwe log toont `engine-periodes (frames): … min N`. Bij `min 480` kan het niet, en dat is de gewone situatie bij USB Audio-class-drivers. Draait de engine al op 10 ms voor een andere app, dan krijgt LocalVoice ook 10 ms (`nu 480`).

### B. 1 ms frames (protocol v2)

Beide mics leveren 144 samples per 3 ms. Met 240-sample frames valt een capture-periode zelden samen met een framegrens. Gevolg: samples wachten 0–2 ms (gemiddeld ~2 ms) op hun frame, en de pakketten komen aan in een onregelmatig ritme van 6/6/3 ms. Dat ritme is erger dan de `remote_period` van 3 ms die de ontvanger voor zijn kruismoment-reserve gebruikt. Met 48-sample frames is elke gangbare periode (96, 144, 240, 480) een geheel aantal frames, dus elke periode gaat meteen de deur uit. Alleen 2,67 ms (128 samples) wacht nog gemiddeld ~0,3 ms.

Kosten: 1000 pakketten/s per richting, ~132 bytes UDP-payload, met headers ~1,4 Mbit/s. Op gigabit-ethernet is dat niets, en ChaCha20-Poly1305 kost per pakket ~1 µs. Bijwerkingen in de code: de jitterbuffer heeft nu 320 slots van 1 ms (320 ms venster, 30 KB), verlies-maskering faded over 1 ms in plaats van 5 ms (een verloren pakket kost nu ~2 ms dip), en overslaan/stilte invoegen gaat per 1 ms (fijner, dus minder hoorbaar). Er zat één valkuil in: bij het primen kwam de buffer een frame tekort voor het eerste render-verzoek. Dat is opgelost door ook op `out.len()` te wachten.

**Draad-incompatibel:** `PROTOCOL_VERSION` 1 → 2. Beide pc's moeten tegelijk bijgewerkt worden. Een v1- en een v2-pc negeren elkaars beacons en zien elkaar dus niet.

Gemeten (model): zendwacht 3,66 → 1,66 ms. PC1→PC2 23,4 → 20,9 ms en PC2→PC1 17,2 → 13,6 ms, bovenop C. De spreiding p1–p99 bij PC1→PC2 krimpt van 4,8 naar 0,7 ms, omdat de aanvoer nu regelmatig is.

### C. Wachtrijmarge in het buffer-doel meten (D31 herzien)

Het oude doel `2 × 2 ms + min(perioden) + headroom` bevat één marge voor "een render-event vraagt meer dan één periode" (shared mode met een wachtrij die tekortkomt). Een exclusive-apparaat vraagt altijd precies één periode, dus daar was die 2 ms pure vertraging. Nieuw: de marge is het grootste verzoek boven één periode van de afgelopen 2 s, begrensd op 2 ms. Tot er gemeten is, geldt 2 ms. Winst: −2 ms op PC1 (exclusive), −0,5 tot −1,5 ms bij shared mode. Nieuwe 3-uurssimulaties met exclusive render (5→5 ms, 5→3 ms, 3→3 ms) lopen zonder underruns.

### D. Jitterreserve 1 ms

De tweede 2 ms-marge dekt timing-jitter: te laat wakker worden en netwerk. Gemeten op de pc's van de gebruiker is dat 0,6–1 ms, en de switch voegt < 0,1 ms toe. Nieuw: `JITTER_RESERVE` = 1 ms. Grotere haperingen blijven zelfcorrigerend. Een underrun verhoogt de headroom (max. 5 ms per keer), en een dal onder de reserve voegt in een stil moment stilte in en verhoogt de headroom met 1 ms. In het model levert dit 1 ms op, zonder underruns, ook in de "+druk"-variant met pieken tot 2,1 ms. Risico: Windows-DPC-pieken van meerdere ms (wifi-, GPU- of USB-drivers) geven na de start een paar dips voordat de headroom zich instelt. Daarom is een veldcheck nodig (zie onder).

### E. Render-wachtrij bij de Windows-engine

De render-callback hield `periode + 2 ms` in het apparaat. Een continu spelend apparaat eet bij te laat wakker worden van die 2 ms; daar is de marge nuttig. De Windows audio-engine in shared mode pakt per pass precies één periode en signaleert ons direct daarna. De padding bij een event is daar dus altijd precies de marge, hoe laat we ook wakker worden. Missen we een hele pass, dan redt 2 ms het ook niet. Nieuw (`RenderQueue`): blijkt over 2 s nooit iets van de marge opgegeten (≤ 0,1 ms), dan zakt hij met 0,25 ms per 2 s naar 0,5 ms. Wordt er ooit iets opgegeten, of loopt de wachtrij leeg, dan gaat hij meteen terug naar 2 ms. Continue apparaten, zoals de harnas-kaart, gedragen zich dus exact als voorheen.

Model (+engine): PC1→PC2 39,2 → 37,7 ms, zonder apparaat-underruns. Een eerste versie die de marge aan de gemeten vertraging aanpaste, gaf bij continue apparaten 16–134 apparaat-underruns per 50 min. Daarom gebruikt de huidige versie een strikt "pull of niet"-criterium.

### F. Headroom en dips (niet veranderd)

De veldlogs tonen bijna-lege dips en een headroom van 4–10 ms. Het +radio-model (gemiddeld elke 2 s een gat van 0–15 ms) reproduceert dat: headroom 11–12 ms. Snellere afbouw, gemeten met 5 seeds × 600 s, PC1→PC2:

| Afbouw headroom | Latency p50 | Underruns (na opwarmen) | Stilte ingevoegd |
|---|---|---|---|
| 1 ms / 5 min (huidig) | 32,9 ms | 6 | 34 ms |
| 1 ms / 1 min | 31,8 ms | 11 | 54 ms |
| 1 ms / 30 s | 30,8 ms | 25 | 96 ms |
| 1 ms / 10 s | 29,3 ms | 73 | 206 ms |

Elke underrun is een hoorbaar gaatje. 3,5 ms winnen voor 12× zoveel gaatjes is geen goede ruil. De headroom doet hier wat hij moet doen: een radio-gat van 10 ms is alleen op te vangen met ~10 ms reserve. Beter, maar nog niet gebouwd:

* **Statistiek in plaats van integreren:** zet de headroom op bijvoorbeeld het op-één-na-grootste tekort van de laatste 5 minuten. Eén losse dip kost dan geen blijvende latency, en herhaalde dips wel. Of dat wint, hangt af van hoe vaak de gaten in het echt voorkomen. **Eerst meten:** de log telt dips en underruns met tijdstip, dus een sessie van een uur laat de echte verdeling zien.

  **Update 2026-12-23: de app rekent dit nu zelf uit.** Tijdens een gewoon gesprek loopt een schaduwberekening mee van wat experiment `stat_headroom` met dezelfde dips gedaan zou hebben. Na het gesprek staat in de log (en in het venster) hoeveel ms dat had gescheeld en hoeveel tikjes het had gekost. Getoetst in het model door het experiment echt aan te zetten (3 × 1 uur per rij):

  | Gat gemiddeld elke | Capture → render | Reserve nu | Winst voorspeld / echt | Tikjes nu → voorspeld / echt |
  |---|---|---|---|---|
  | 2 s, tot 15 ms | 10 → 3 ms excl. | 17,2 ms | 2,9 / 2,5 ms | 11 → 24 / 22 |
  | 2 s, tot 15 ms | 3 → 10 ms | 8,2 ms | 0,9 / 0,5 ms | 6 → 21 / 24 |
  | 30 s, tot 10 ms | 10 → 3 ms excl. | 6,7 ms | 0,5 / 0,3 ms | 3 → 11 / 12 |
  | 30 s, tot 10 ms | 3 → 10 ms | 4,8 ms | 2,1 / 1,7 ms | 12 → 49 / 47 |
  | 120 s, tot 15 ms | 10 → 3 ms excl. | 14,1 ms | 6,7 / 8,5 ms | 19 → 39 / 45 |
  | 120 s, tot 15 ms | 3 → 10 ms | 7,0 ms | 5,0 / 4,9 ms | 9 → 35 / 34 |
  | 600 s, tot 15 ms | 10 → 3 ms excl. | 5,7 ms | 4,9 / 5,0 ms | 10 → 13 / 13 |
  | 600 s, tot 15 ms | 3 → 10 ms | 2,0 ms | 1,8 / 1,8 ms | 6 → 10 / 10 |

  **Fout gevonden (2026-12-23):** na een underrun voegde de regelaar bij het volgende meetvenster nog eens 1–2 ms stilte in, terwijl de underrun de buffer al had bijgevuld. Een tweede gaatje dus. Weggehaald. Model, 4 soorten gaten × 2 apparaatcombinaties × 3 × 0,5 uur: vertraging gelijk (gem. 30,9 → 31,0 ms), underruns 66 → 63, ingevoegde stilte 214 → 82 ms. Met `stat_headroom`: underruns 142 → 139, stilte 412 → 140 ms. Ook de +1 ms reserve weglaten die erbij hoort geeft 0,7 ms winst maar 80 underruns; dat is niet gedaan.

  **Experiment `lean_reserve` (2026-12-23).** Als een gat toch wordt opgevuld met de voortzetting van de stem (`conceal_pitch`), hoeft de reserve niet elk gat te dekken. De reserve is dan wat de op-tien-na-ergste halve seconde van de laatste 5 minuten nodig had. Ook de vaste marge voor het moment waarop een zendblok en een render-event van volgorde wisselen (de kleinste van de twee perioden, 3 ms bij deze pc's) vervalt: wat dat echt kost komt vanzelf in dezelfde statistiek terecht. Losse dips vullen de buffer niet meer, en wat te veel is wordt naadloos weggehaald. Model, gaten tot 15 ms, 2 × 29 minuten:

  | Capture → render | Gat gemiddeld elke | Vertraging gem. nu → `lean_reserve` | Gaten per uur nu → dan |
  |---|---|---|---|
  | 3 → 3 ms excl. (Nova-mic naar PC1) | geen | 12,5 → 10,6 ms | 0 → 26 van 1 ms |
  | | 120 s | 23,2 → 11,2 ms | 6 → 49 |
  | | 30 s | 24,3 → 13,7 ms | 3 → 111 |
  | | 2 s | 26,7 → 24,3 ms | 3 → 54 |
  | 3 → 10 ms gedeeld (PC1 naar de Nova) | geen | 19,9 → 16,9 ms | 0 → 0 |
  | | 120 s | 28,9 → 17,5 ms | 7 → 24 |
  | | 30 s | 28,0 → 18,2 ms | 6 → 78 |
  | | 2 s | 32,8 → 28,0 ms | 1 → 107 |
  | 10 → 3 ms excl. | geen | 20,2 → 17,5 ms | 0 → 0 |
  | | 120 s | 32,9 → 18,6 ms | 8 → 34 |
  | | 30 s | 35,9 → 21,5 ms | 7 → 108 |
  | | 2 s | 38,7 → 36,2 ms | 3 → 70 |

  Bij 7 × 3 uur klokdrift zonder radiogaten: 0 tot 7 gaten per uur. De app voorspelt ook van dit experiment wat het in een echt gesprek zou schelen (model, winst voorspeld / echt: 6,4 / 7,3, 11,2 / 10,8 en 3,0 / 3,0 ms; gaten 42 / 45, 13 / 11 en 0 / 0). Hoorbaarheid, gemeten op nagebootste spraak: klankverschil rond een gat 13,0 tot 15,1 dB (126 gaten); gewone spraak 10,7 dB, een gat met stilte 48,8 dB. Dus bijna, niet helemaal, weg. Niemand heeft er nog naar geluisterd.

  Lees: bij zeldzame gaten is het pure winst (5 ms voor 1 extra tikje per uur), bij gaten elke halve minuut niet.
* **Bron aanpakken:** het gat zit in de radio van de *mic*. Een korter USB-pad (dongle aan een voorpoort of verlengkabel, zodat de dongle vrij zicht heeft op de headset, weg van USB 3-poorten vanwege 2,4 GHz-storing) helpt waarschijnlijk meer dan elke buffer-truc.

### G. Fase-bewuste jitterbuffer (analyse, niet gebouwd)

De `min(perioden)`-term (hier 3 ms) bestaat voor het kruismoment. Bij een kleine klokdrift schuift de fase tussen aankomst en render-event langzaam op. Zolang een burst net vóór het render-event binnenkomt, is het dal na de render T. Wisselt de volgorde, dan ziet dat ene event de burst nog niet en moet T al die periode dekken. Een regelaar die alleen het dal ziet, moet die periode dus altijd in reserve houden.

Een fase-bewuste buffer kent de aankomsttijden ten opzichte van de render-events. Hij weet dan dat er geen kruising aankomt zolang de fase ver van 0 is, en kan het gemiddelde dichter op het minimum leggen. De natuurkunde laat dat alleen toe als de fase ver van 0 is: rond het kruismoment heb je die periode reserve hoe dan ook nodig. Gemiddeld over de beat-cyclus scheelt het hooguit ~P/2, dus ~1,5 ms bij 3 ms periodes en ~5 ms bij 10 ms. Daarvoor moet de regelaar een tweede toestandsvariabele krijgen (fase en de afgeleide daarvan uit de drift), en de 3-uurs-driftsimulaties moeten opnieuw bewezen worden. Voor deze opstelling (3 ms aan beide zenderkanten) zijn de opbrengst en de complexiteit niet in verhouding. Pas interessant als er ooit 10 ms-mics in het spel zijn.

### H. Net-thread-prioriteit

Ontvangen pakketten wachten in een ring op het volgende render-event. Wordt de net-thread door een zware game langer opgehouden dan tot dat event, dan is dat pakket een hele render-periode te laat. Dat is jitter, en jitter levert headroom op. De spec noemde Net RX al "hoog", maar de code zette dat niet. Nu krijgt de net-thread MMCSS "Pro Audio" (best effort, alleen Windows).

### Overige punten

* **UDP-socketbuffers / Nagle:** Nagle bestaat niet voor UDP. Grotere socketbuffers voegen geen latency toe zolang er geen wachtrij ontstaat, en die is er op een LAN niet. Niets te winnen.
* **QoS/DSCP:** op een stil thuisnetwerk met één switch is er geen congestie. Niets te winnen.
* **Timerresolutie:** alles is event-gedreven (WASAPI-events, blocking `recv`), dus `timeBeginPeriod` helpt niet.
* **Audio-"verbeteringen" (APO's) en ruimtelijk geluid** op het Chat-endpoint voegen in shared mode verwerking toe. Uitzetten in Geluidsinstellingen → Eigenschappen → Verbeteringen kost niets.
* **Stroombeheer:** "USB selectief onderbreken" en agressieve energieschema's kunnen USB-audio-hikjes geven. Dat zijn precies de dips die headroom opbouwen.
* **Variabele framegrootte (J):** na B is de framewacht 0 voor elke periode van hele milliseconden, dus niet nodig.

## Prototypes in deze branch

| Commit | Wat | Draad-compatibel |
|---|---|---|
| Harness: scenario … | Scenario "echte pc's", exclusive-render in de sim-kaart | ja |
| Deterministic latency model … (+3 kleine vervolgcommits) | `--model`, `LOCALVOICE_SEEDS`, glitches na opwarmen, `+engine`-variant | ja |
| Playout: measure the render-queue margin … | C | ja |
| Exclusive mode: try the device's native format … | A (formaat) | ja |
| WASAPI: log the shared-mode engine periods … | A (diagnose) | ja |
| **Protocol v2: 1 ms audio frames** | B | **nee: v2** |
| Playout: 1 ms jitter reserve … | D | ja |
| Render queue: shrink the 2 ms margin … | E | ja |
| Net thread: MMCSS … | H | ja |

### Model, per commit (mediaan p50 in ms, 5 seeds × 600 s; underruns na opwarmen)

| Configuratie | Oud | +C | +B | +D | +E |
|---|---|---|---|---|---|
| PC1→PC2 continu | 24,9 | 23,4 | 20,9 | 19,9 | 19,9 |
| PC2→PC1 exclusive | 19,2 | 17,2 | 13,6 | 12,6 | 12,6 |
| PC1→PC2 +engine | 44,3 | 42,6 | 40,2 | 39,2 | **37,7** |
| PC1→PC2 +radio | 37,0 (2 underruns) | 37,3 (2) | 33,7 (4) | 32,9 (6) | 32,9 (6) |
| PC2→PC1 +radio | 31,4 (2) | 32,4 (3) | 28,0 (1) | 27,3 (2) | 27,3 (2) |
| PC1→PC2 +druk | 26,2 | 25,4 | 22,4 | 21,4 | 21,4 |
| PC2→PC1 +druk | 20,2 | 18,3 | 14,6 | 13,5 | 13,5 |
| 10 ms ↔ 10 ms (standaard) | 31,7 | 30,2 | 30,1 | 29,1 | 29,1 |

Behalve in de +radio-rijen zijn er in geen enkele configuratie underruns. De +radio-rijen hebben er 1–6 per 50 min, tegen 2–3 in de oude code, bij 4–5 ms minder latency; die underruns komen van radio-gaten van tot 15 ms. Ingevoegde stilte blijft ≤ 12 ms per 50 min, en de spreiding p1–p99 is nieuw ±0,4 ms (continu) tot ±1,9 ms (exclusive).

### Harnas (echte tijd, deze VM)

De standaard-runs van 12 s, 5× per variant, afwisselend oud/nieuw gedraaid zodat beide dezelfde VM-drukte zien. De tabel geeft de mediaan over de 5 runs van de mediane tonen-latency, met het bereik daaronder. "Oud" is de code vóór deze branch, inclusief het nieuwe scenario. "Nieuw" is alles behalve H, dat alleen op Windows werkt en hier dus niets verandert.

| Scenario | Richting | Oud | Nieuw | Tikjes+gaten (5 runs) oud / nieuw | Scheduler te laat (max per run) |
|---|---|---|---|---|---|
| echte pc's | A→B (PC1→PC2) | 27,8 (26,9–28,8) | **24,1** (20,8–26,8) | 0 / 0 | 6–15 ms / 4–9 ms |
| echte pc's | B→A (PC2→PC1) | 22,4 (21,2–32,9) | **20,0** (18,0–23,1) | 4 / 4 | 7–15 ms / 7–12 ms |
| low-latency 2,67 ms | A→B | 22,8 (20,8–27,5) | **17,5** (16,6–22,7) | 4 / 1 | 6–19 ms / 8–21 ms |
| low-latency 2,67 ms | B→A | 26,5 (21,7–29,7) | **19,3** (14,9–20,5) | 5 / 1 | 9–29 ms / 8–20 ms |
| standaard 10 ms | A→B | 36,7 (36,5–38,4) | **35,3** (34,1–36,6) | 0 / 0 | 6–12 ms / 9–15 ms |
| standaard 10 ms | B→A | 36,4 (36,2–36,9) | **33,9** (33,8–36,3) | 0 / 0 | 8–12 ms / 8–15 ms |

Alle tikjes en gaten vallen in runs waarin de VM threads 7+ ms te laat wekte. Het harnas markeert die als "niet beslissend": oud 2 keer en nieuw 2 keer per scenario met 3 ms-apparaten, en 0 bij 10 ms. Geen enkele run faalde. Het harnas laat dezelfde richting zien als het model, met 2–7 ms winst. De absolute getallen liggen hoger door de VM-ruis: het harnas meet tot de onset van een toon, en de headroom groeit bij elke scheduler-piek. `cargo test` (inclusief alle harnas-scenario's en de 3-uurs-simulaties) is groen.

## Wat op de echte pc's gecontroleerd moet worden

1. **Beide pc's tegelijk bijwerken** (protocol v2). Na de start moet het icoon weer groen worden.
2. **PC2-log, regel met de koptelefoon:** de streambeschrijving toont nu `engine-periodes (frames): …` en, bij een lage-latency-poging, de technische reden van de terugval. Met die regel kunnen we kiezen tussen formaat, Sonar/andere app, of "driver kan niet".
3. **Lage-latency modus op PC2 nog eens proberen.** Lukt exclusive voor de koptelefoon nu wel (24-bit of eigen formaat), check dan of game en Discord nog geluid hebben. Zo niet, dan alleen gebruiken als de Nova 5 een aparte Chat-uitgang heeft.
4. **Statistieken na ~10 min, op beide pc's:** doel (dal) hoort op PC1 ~4 ms te zijn (exclusive) en op PC2 ~4–5 ms, plus headroom. De padding (`queue`) op PC2 hoort van ~2 naar ~0,5 ms te zakken. Underruns en stiltes per uur vergelijken met de oude logs.
5. **Een uur gamen:** tikjes? Zo ja, kijk in de log of het underruns zijn (jitterreserve D, of headroom) of apparaat-wachtrij-tikjes (E). Elk van beide is met één constante terug te draaien (`JITTER_RESERVE`, `MIN_QUEUE_MARGIN`).
6. **Clap-test** (spec "Testing Strategy") vóór en na, om de externe posten (radio, USB, DAC) te kennen. Die blijven over als de software op ~12 ms zit.

## Aanbeveling

* **Mergen:** het harnas-scenario en het model (meetgereedschap), C, A-formaat, A-diagnose, B en H. Laag risico, en B levert de meeste winst. B vraagt een gelijktijdige update van beide pc's.
* **Mergen en in het veld controleren:** D en E. Beide zijn zelfherstellend en met één constante terug te zetten. Ze leveren samen 2,5 ms op PC2 en 1 ms op PC1.
* **Niet doen:** snellere headroom-afbouw (F). Eerst een uur aan veldlog verzamelen over hoe vaak de radio-gaten voorkomen.
* **Grootste volgende stap:** PC2's koptelefoon onder de 10 ms shared mode krijgen (A). Dat is goed voor ~25 ms, meer dan al het bovenstaande samen.

- **De klokregelaar liep weg bij regelmatige haperingen (gevonden en hersteld 2026-12-23, standaardgedrag).** Gezien in de duurproef met de echte exe: geen klokverschil, toch elke minuut zo'n 50 ms geluid weggegooid. De regelaar stuurde op de laagste buffervulling van de laatste 2 s. Elke hapering telde dus als "te weinig voorraad", terwijl de headroom daar juist voor is. Omgekeerd telde "veel te veel voorraad" (meer dan 5 ms) niet mee, omdat dan frames worden weggegooid. Zo liep hij naar -1000 ppm: hij maakte zelf extra geluid en gooide dat weer weg. Nu stuurt hij op de op-twee-na-laagste vulling; alleen het deel van een dip dat dieper is dan de headroom telt nog. Zonder headroom verandert er niets. Model, 4 × 29 minuten:

  | Situatie (3 → 3 ms excl.) | Vertraging gem. | 99 % onder | Weggegooid per uur | Gaten per uur |
  |---|---|---|---|---|
  | geen haperingen | 12,2 → 12,2 ms | 13,6 → 13,6 ms | 0 → 0 | 0 → 0 |
  | radiogat tot 15 ms, elke 5 s | 26,6 → 24,9 ms | 31,9 → 27,0 ms | 1316 → 0 ms | 3 → 1 |
  | threads tot 15 ms te laat, elke 2 s | 27,5 → 25,0 ms | 35,1 → 27,3 ms | 2770 → 0 ms | 3 → 1 |
  | threads tot 30 ms te laat, elke 10 s | 34,8 → 32,3 ms | 40,5 → 38,5 ms | 744 → 127 ms | **37 → 69** |

  De laatste regel is de keerzijde: haperingen langer dan de maximale headroom (20 ms) werden soms toevallig opgevangen door de te volle buffer. Het experiment `robust_trough` (een zwakkere vorm hiervan) is vervallen.

  Op nagebootste spraak met een radiogat elke 2 s maakte dit het grootste hoorbare verschil: 829 hoorbare sprongen per uur → 3 (elke weggegooide frame is een sprong in het geluid).

- **Sneller hersteld na een hapering (2026-12-23, standaardgedrag).** Staat een pc of het netwerk even stil (level laden, uit slaapstand), dan komt alles daarna in één keer aan en is de buffer te vol. Dat werd pas na 2 s opgemerkt en in doorlopende spraak na nog eens 2 s weggegooid. Meer dan 20 ms te veel gedurende een heel meetvenster geldt nu direct als achterstand: na 0,5 s (in een pauze) tot 1,0 s weg, was 2,0 tot 4,0 s.

- **Onderbrekingen beginnen zonder tik (2026-12-23, standaardgedrag).** Bij een verloren pakket, een lege buffer of ingevoegde stilte werd het vorige stukje herhaald vanaf het begin, terwijl het uitdoofde. Dat gaf aan het begin een sprong van ruim de helft van de volle uitslag. Nu speelt het achterstevoren, dus precies aansluitend. Grootste stap in een toon van 9000: 10574 → 314 (de toon zelf: 247). Bij weggegooide frames komt er een overgang van 1 ms: 2350 → 474. Het gat zelf blijft hoorbaar; daarvoor is `conceal_pitch`.

- **Alles aan, door de hele keten (2026-12-23, `tests/harness.rs`).** Echte engines, threads en UDP, gesimuleerde geluidskaarten, mediaan van 9 à 10 tonen, 0 tikjes en 0 gaten:

  | Scenario | Alles uit | Alle experimenten aan (zonder `short_clicks`) |
  |---|---|---|
  | jullie pc's: PC1 → PC2 (3 → 10 ms gedeeld) | 20,6 ms | 17,3 ms |
  | jullie pc's: PC2 → PC1 (3 → 3 ms excl.) | 15,0 ms | 10,9 ms |
  | 10 ms ↔ 10 ms gedeeld | 34,1 ms | 24,4 / 24,0 ms |
  | 2,67 ms ↔ 2,67 ms | 13,3 ms | 11,2 / 10,3 ms |

  Hier zit de winst in `lean_reserve`; de `nova_*`-experimenten doen iets met echte Windows-apparaten en tellen in deze test niet mee. Met `short_clicks` aan vindt deze test zijn tonen niet: hij zoekt een begin dat binnen 1 ms van stil naar luid gaat, en die fade-in duurt dan met opzet 10 ms. De rondetijdmeting in de app gaat om de gate heen en werkt wel (`tests/roundtrip.rs`, alles aan: 5 van 5).

- **Vóór en na de nacht van 23-12-2026.** Hetzelfde model en dezelfde opstelling als bij de gebruiker, met de code van `978cea8` (vóór) en van nu. Klokverschil 60 ppm, per regel 4 x een half uur; "hapert" = de microfoon levert tot 15 ms te laat. Gemiddelde vertraging, met tussen haakjes de gaten per uur:

  | Richting | Microfoon | Vóór | Nu, standaard | Nu, met `lean_reserve` |
  |---|---|---|---|---|
  | PC1 → PC2 | hapert niet | 19,9 ms (0) | 19,9 ms (0) | 16,8 ms (0) |
  | | elke 60 s | 28,6 ms (7) | 28,2 ms (6) | 17,6 ms (40) |
  | | elke 5 s | 31,7 ms (4) | 30,9 ms (3) | 25,4 ms (102) |
  | | elke 2 s | 33,4 ms (4) | 32,4 ms (3) | 28,0 ms (104) |
  | PC2 → PC1 | hapert niet | 12,5 ms (0) | 12,5 ms (0) | 10,1 ms (17) |
  | | elke 60 s | 23,5 ms (5) | 22,8 ms (5) | 11,2 ms (66) |
  | | elke 5 s | 27,1 ms (2) | 25,2 ms (0) | 22,1 ms (108) |
  | | elke 2 s | 28,7 ms (1) | 26,8 ms (2) | 24,3 ms (57) |

  De gaten van `lean_reserve` worden opgevuld met stem; die van de andere kolommen zijn stilte. Niet in deze tabel: na elke herstart van het geluid op de ene pc hield de andere tot 20 ms extra vertraging over (buffer 4,0 → 21,9 ms na 0,8 s stilte). Dat is nu 0.
