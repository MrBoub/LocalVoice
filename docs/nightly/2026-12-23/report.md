# Nachtrun 23 december 2026 — rapport

**Status:** klaar · **Branch:** `claude/nightly-2026-11-18` · **Basis:** `978cea8` · **PR:** [LocalVoice PR 11 (concept)](https://github.com/MrBoub/LocalVoice/pull/11)
**Looptijd:** 01:35–10:00 · **Items:** 48 klaar, 3 afgevallen, 0 geparkeerd · **Omvang:** 53 bestanden, +6500 / −560 regels
**Pagina met grafiek en luisterfragmenten (privé):** https://claude.ai/artifact/DZD9DYd3zehDLA5pWUb2vc
**Build:** [LocalVoice van CI-run op `bb789e1`](https://github.com/MrBoub/LocalVoice/actions/runs/51276616061/artifacts/17638114455) (laatste wijziging in de app; daarna alleen een test en documentatie)

> **Werk beide pc's tegelijk bij.** Terug: de [vorige build (`978cea8`)](https://github.com/MrBoub/LocalVoice/actions/runs/44275996376/artifacts/14413869792). Instellingen en koppeling blijven staan.

## In het kort

1. **Standaard, zonder haperingen, is er vannacht niets sneller geworden.** De winst zit in wat er rond haperingen en herstarts gebeurt, en in de experimenten.
2. **Grootste vondst: een fout die vertraging liet oplopen.** Elke keer dat de ene pc zijn geluid herstartte (instelling, headset, experiment), hield de andere tot 20 ms extra vertraging over, die met 1 ms per 5 minuten zakte. Dat kan verklaren waarom proberen tot nu toe niets leek op te leveren. Opgelost.
3. **Grootste kans: "Tikjes wegwerken + kleine reserve"**, 2 tot 12 ms sneller in het model, vooral als de draadloze microfoon hapert.
4. **Alles is gemeten in modellen, simulatie en een Wine-lab.** Niets is getest op echte Windows-pc's, en niemand heeft het resultaat beluisterd.

## Vóór en na (model van jullie opstelling, gemiddelde vertraging)

| Richting | Microfoon hapert | Vóór | Nu, standaard | Nu, kleine reserve |
|---|---|---|---|---|
| PC1 → PC2 | niet | 19,9 ms | 19,9 ms | 16,8 ms |
| | elke 60 s | 28,6 ms | 28,2 ms | 17,6 ms |
| | elke 5 s | 31,7 ms | 30,9 ms | 25,4 ms |
| PC2 → PC1 | niet | 12,5 ms | 12,5 ms | 10,1 ms |
| | elke 60 s | 23,5 ms | 22,8 ms | 11,2 ms |
| | elke 5 s | 27,1 ms | 25,2 ms | 22,1 ms |

Dit is netwerk + buffer, zonder de headsets zelf. Prijs van de kleine reserve: 0 tot 108 gaatjes per uur, opgevuld met stem in plaats van stilte.

## Veranderd in het standaardgedrag

| Item | Wat | Gemeten |
|---|---|---|
| B47 | Herstart van de andere pc kost geen vertraging meer | buffer na 0,8 s stilte 4,0 → 21,9 ms, nu 4,0 → 4,0 |
| B49 | "Automatisch vergelijken" klopt daardoor beter | verschil tussen eerste en laatste meting tot 12 ms, nu hooguit 2,2 (zwaar overbelast: 16,6 → 6,9) |
| B37 | Klokregelaar liep op hol bij regelmatige haperingen | 2 ms minder vertraging; 1300–2800 ms/u weggegooid geluid → 0 |
| B39 | Gaten en sprongen beginnen niet meer met een tik | sprong in de golfvorm 10574 → 314 (gewone toon: 247) |
| B38 | Na een bevriezing sneller terug | 2–4 s → 0,5–1 s |
| B31 | Geen tweede gat na elke hapering | 62 % minder ingevoegde stilte |
| B4 | Gate knipt je eigen stem minder weg als je tegelijk praat | 36 % → 7 % weg (simulatie) |
| B40 | Dempen en volume zonder tik | sprong 301 en 245, gewone toon 244 |
| B23 | Volume boven 100 % kraakt niet | vervorming 8 % → 0,3 % |
| B7 | Vindt de andere pc ook met VPN of virtuele netwerkkaart | oud: nooit, nieuw: 1–2 s (lab) |
| B2, B18 | Start zonder geluidsapparaat; start opnieuw na een crash | weer in de lucht na 3 s (lab) |
| B17 | Herhaald oud pakket beëindigt geen lopend gesprek | test faalt zonder de wijziging |

**Venster:** drie tabbladen, sneltoets instellen door hem in te drukken, pc-namen, zichtbaar of de ander gedempt is, "Hoor jezelf", venster open bij de eerste start, icoon en versie in de exe.
**Voor onderzoek:** samenvatting per gesprek, met waar het haperde (microfoon, koptelefoon of pakketten), en een knop met het experiment dat dat gesprek het meest had versneld.

## Achter een schakelaar (standaard uit, tabblad Geavanceerd → Experimenten)

| Schakelaar | Zet aan op | Wat | Risico |
|---|---|---|---|
| Tikjes wegwerken + kleine reserve | de pc die sneller wil **horen** | zie tabel hierboven | meer, maar opgevulde gaatjes |
| Tikjes wegwerken | idem | gat gevuld met stem; geluidssprong 48,8 → 10,7 dB (gewone spraak: 11,0) | kan metalig klinken |
| Toetsenbord en muis minder horen | de pc met het toetsenbord | gate open tijdens tikken 86 → 25 %, klik 5 dB zachter; echte opnames van 13 toetsenborden en muizen | heel zachte woordbegin kan iets zachter zijn |
| Minder ruis terwijl je praat | de pc met de ruis | ruis −11 dB, tussen woorden −5 tot −9 dB, 0,02 ms vertraging | alleen met nagebootste spraak gemeten |

Alle geluidsexperimenten samen kosten 3 % van één processorkern extra (15,6 → 18,4 %, onder Wine).

## Rode vlaggen

- **B37 heeft een keerzijde.** Haperen threads langer dan 20 ms, dan zijn er in het model meer onderbrekingen: 37 → 69 per uur bij een hapering van 30 ms elke 10 s. Hoor je na de update juist méér onderbrekingen, dan is dit de eerste verdachte.
- **B4 leert trager.** De gate heeft ongeveer 5 s in plaats van 3 s nodig om te wennen. In een druk begin komt in de eerste 2 s meer van de stem van de ander door (86 % in plaats van 53 %).
- **Twee rode CI-runs**, op `b036d29` (vergelijktest) en `05d496e` (rondetijdtest, alleen documentatie gewijzigd). De andere run op dezelfde commit slaagde beide keren. In de tweede stond de bouwserver aantoonbaar 531 ms stil. Omdat ze vlak na B47 kwamen, heb ik nagegaan of die de oorzaak was. Dat is niet zo: met bevriezingen van 60 ms slaagt de vergelijktest met de oude code 1 van de 4 keer en met de nieuwe 4 van de 4. De tests zijn niet aangepast en kunnen dus vaker rood worden als de bouwserver hapert.
- **Procesfout van mij.** `703614b` is gepusht terwijl de harnas-test in die ronde was mislukt; mijn script keek daar niet naar. Nu wel. 14 keer afwisselend vergeleken: 2 keer een hapering met de oude code, 3 keer met de nieuwe. Latere volledige controles waren groen.

## Testprotocol (± 20 minuten, daarna gewoon gamen)

1. Zet de build op **beide** pc's. Praat 2 minuten. Klopt de verbinding en het geluid? Meer hoeft niet per se.
2. **Fout van B47:** kijk op PC1 naar *Vertraging netwerk + buffer*. Zet op PC2 een experiment aan en weer uit. De waarde op PC1 moet na een paar seconden weer ongeveer gelijk zijn.
3. **PC2:** *Geavanceerd → Automatisch vergelijken*, microfoon tegen de oorschelp van dezelfde headset, 2 à 3 minuten.
4. **PC1 en PC2:** zet *Tikjes wegwerken + kleine reserve* aan en speel een avond. Hoor je metalige stukjes of tikjes, zet hem uit.
5. **Beide:** zet *Toetsenbord en muis minder horen* aan. Tik terwijl je zwijgt en vraag de ander of het rustiger is. Zeg daarna zachtjes iets: valt er een woordbegin weg?
6. Stuur na de avond van beide pc's *Statistieken kopiëren*. De regel "Meer dan 3 ms te laat" laat zien waar het hapert.

## Suggesties (jouw keuze, niet gebouwd)

- **Microfoon met draad voor PC2.** Eén review meet ongeveer 15 ms voor de radioverbinding van de Nova 5. Software kan dat niet weghalen.
- **Update van de andere pc via de verbinding.** Handig, maar de ene pc kan dan programma's op de andere zetten. Dat wil ik niet zonder jouw akkoord bouwen.
- **Advies van de andere pc tonen** op het tabblad *Andere pc*, zodat jij ziet welk experiment PC2 zou helpen.

## Bekende beperkingen van de metingen

- Het Wine-lab zegt niets over echte vertraging op Windows, wel over gedrag. Exclusive mode werkt er niet.
- Hoe vaak de Nova 5 echt hapert, is onbekend. Daarvan hangt af hoeveel de kleine reserve oplevert; stap 6 geeft het antwoord.
