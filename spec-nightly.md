# Nachtrun — Spec

> Eén autonome nacht (18 nov 2026, 01:30–± 07:00 NL-tijd) waarin een Claude-sessie zelfstandig latency-verbeteringen voor LocalVoice zoekt, bouwt, meet en als concept-PR aanlevert.

**Status:** Approved · **Datum:** 2026-11-17 · **Basis:** `claude/upbeat-franklin-bmwcnm` @ `5f5c964`

---

## In één oogopslag

| | |
|---|---|
| **Doel** | Latency omlaag. Volle inzet op de Arctis Nova 5 (PC2): die draait nu op 10 ms in gedeelde modus en kost ~25 ms. Daarnaast softwarewinst die het latency-model kan bewijzen |
| **Eerst bouwen** | Knop "Rondetijd meten": de échte vertraging van mond tot oor, inclusief de draadloze headsets |
| **Levering** | Branch `claude/nightly-2026-11-18` met één concept-PR naar `claude/upbeat-franklin-bmwcnm`. De gebruiker merget, de nachtrun nooit |
| **Veiligheid** | Al het nieuwe gedrag zit achter schakelaars onder `[experiments]`, standaard **uit**. Bugfixes in het standaardgedrag zijn toegestaan, maar worden gemarkeerd |
| **Ochtend** | Pushmelding, visuele rapportpagina en een testprotocol van ≤ 30 min. Een controletaak om 07:30 meldt altijd de status |

## Doelen en niet-doelen

**Doelen**
1. Een rondetijdmeting die objectief per experiment vergelijkt op de echte hardware.
2. De Nova 5 onder de 10 ms krijgen, met zoveel mogelijk varianten om 's ochtends op PC2 te proberen.
3. Softwarematige latencywinst van ≥ 0,5 ms per experiment, aangetoond in het model.
4. Een volledig en eerlijk rapport, zodat de gebruiker binnen een half uur weet wat hij moet testen.

**Niet-doelen:** de gate en ruis, het instellen op afstand, de UI (behalve wat de meetknop en de experimenten-schakelaars nodig hebben), en releases.

## Rondetijd meten

```
PC A (start)                                   PC B (gemeten)
 chirp ─► uitgaande audio ─► netwerk ─► headset B ──(oorschelp)──► mic B
   ▲                                                                │
   └──── kruiscorrelatie ◄── inkomende audio ◄── netwerk ◄──────────┘
rondetijd = A→B (software + radio uit) + B→A (radio mic + software)
```

- **Starten:** met de knop in het instellingenvenster op A. De gebruiker van B houdt de microfoon van haar headset tegen haar eigen oorschelp.
- **Meting:** 5 chirps (logaritmische sweep, ~200 ms) met pauzes. A berekent de vertraging per chirp met kruiscorrelatie en toont de mediaan, de spreiding en een kwaliteitslabel. "Onbetrouwbaar" verschijnt bij een zwakke correlatiepiek of een spreiding van meer dan 2 ms.
- **Gate op B:** bericht `measure_start` / `measure_stop` over het versleutelde control-kanaal. Dit mag alleen als op B het vinkje "Andere pc mag wijzigen" aanstaat (D3).
  - De gate staat **alleen open zolang er chirps klinken, maximaal 10 s**. Daarna sluit hij altijd, ook bij verbindingsverlies, een crash, een audio-herstart of het afsluiten van de app.
  - De toestand wordt nooit opgeslagen. B toont "Meting bezig".
  - De chirps klinken hoorbaar in B's headset, dus de meting kondigt zichzelf aan en stiekem meeluisteren is uitgesloten.
- **Leren van de gate:** het leren wordt **bevroren** tijdens de meting (ruisvloer en bleed-ratio), en de toestand van daarvoor wordt daarna teruggezet.
- **Verstoringen:** wijzigingen op afstand worden geweigerd zolang een meting loopt. Een audio-herstart breekt de meting af.
- **Resultaat:** komt in het log en in "Statistieken kopiëren", met de stand van alle experimenten erbij.
- **Interpretatie:** de rondetijd telt beide richtingen op. Ook omgekeerd meten (vanaf B) geeft samen met de modelwaarden per richting een verdeling over de twee richtingen.

## Experimenten

- Elk experiment staat in `config.toml` onder `[experiments]` (`#[serde(default)]` = uit) en is te schakelen in de sectie "Experimenten" van het instellingenvenster. Schakelen gebeurt alleen lokaal, nooit op afstand.
- Een test controleert dat een oude config blijft laden en dat een nieuwe config laadt in de oude build.
- **Nova 5 (volle inzet):** varianten die alleen op hardware te bewijzen zijn. Ze worden gemarkeerd als "onbewezen, test op PC2". Denk aan:
  - andere formaten en kanalen voor exclusive mode;
  - de kleinste periode van IAudioClient3 met andere formaten;
  - een expliciete keuze van het apparaat zonder Sonar, of een ander endpoint;
  - een terugval die toont wat de driver werkelijk accepteert.
- **Software:** bijvoorbeeld een fase-bewuste jitterbuffer, statistische headroom, en de render-wachtrij. Ze tellen alleen mee als het latency-model ≥ 0,5 ms winst toont en het harnas niet slechter is (D5, D6).
- **Protocol:** de protocolversie mag omhoog (D9). De gebruiker werkt altijd beide pc's tegelijk bij; het rapport zegt dat met nadruk.
- **Omvang:** maximaal ~3 experimenten in het testprotocol voor de ochtend.

## Kwaliteitspoorten

| Poort | Regel |
|---|---|
| CI | `cargo fmt --check`, `clippy -D warnings` voor Linux en Windows, en alle tests inclusief het harnas. **Nooit tests, drempels, CI-instellingen of lints afzwakken.** Is de CI rood, dan blijft de PR een concept met het label rood in het rapport. Een haperende test mag één keer opnieuw draaien en wordt dan als zodanig gemeld |
| Winst | Het latency-model toont ≥ 0,5 ms in minstens één richting (`--model`, meerdere seeds). Het harnas is niet slechter (oud en nieuw om en om, mediaan van 5 runs) |
| Tikjes | Accepteren mag ongeacht de tikjes-statistiek (D5). Een experiment met meer underruns of ingevoegde stilte dan zonder krijgt wel een **rode vlag** in het rapport |
| Crates | Bekend en onderhouden, versie ≥ 2 weken oud, vastgezet met `=x.y.z`, licentie MIT/Apache/BSD, en geen build-script dat iets downloadt. Controleer de wijzigingen in `Cargo.lock`. Bij voorkeur nul nieuwe crates. Elke crate staat in het rapport met de reden |
| Geheimen | Geen geheimen of tokens, geen nieuwe workflow-triggers, en geen `pull_request_target` |

## Levering en rapportage

1. **Bij de start:** de branch aanmaken vanaf de basis, direct een concept-PR openen met een "bezig"-tekst, en de basis-latency meten met het model.
2. **Na elk afgerond onderdeel:** committen (één onderdeel per commit), pushen, de PR-tekst bijwerken, en `docs/nightly/2026-11-18.md` bijwerken met de tussenstand.
3. **Aan het eind:**
   - de CI-uitslag van de branch afwachten en in het rapport zetten;
   - een visuele rapportpagina publiceren (een Claude Artifact). Daarop staan per experiment de latency per richting oud tegenover nieuw, de tikjes-statistiek met rode vlaggen, de status van de Nova 5-varianten, de link naar de CI-build en de vorige build om naar terug te gaan;
   - het **testprotocol** in het Nederlands in de PR en op de pagina. Eerst beide pc's bijwerken, dan een basismeting met alle experimenten uit, en dan per experiment aanzetten, opnieuw meten en "Statistieken kopiëren";
   - een pushmelding.
4. **Bugfixes in het standaardgedrag (D10):** zijn toegestaan met een regressietest, als losse commit, en gemarkeerd met "⚠ wijzigt standaardgedrag".
5. **Controletaak om 07:30:** stuurt altijd een melding met de status: klaar, nog bezig, vastgelopen, of CI rood.

## Security Considerations

- De rondetijdmeting zet de gate van de ander open. Dat mag alleen als het vinkje voor wijzigen op afstand aanstaat, maximaal 10 s, alleen terwijl de chirps klinken, en de gate sluit altijd. Het risico is aanvaard (D3), omdat de meting hoorbaar is voor de persoon die gemeten wordt.
- Experimenten zijn niet op afstand te schakelen.
- Voor nieuwe crates gelden de regels uit de kwaliteitspoort (supply chain).
- De CI krijgt geen geheimen of nieuwe triggers.

## Edge Cases

| Situatie | Gedrag |
|---|---|
| Gebruikslimiet of crash midden in de nacht | Het werk tot dan toe is gepusht en de PR beschrijft de stand. De controletaak om 07:30 meldt het |
| CI rood | De PR blijft een concept, het rapport zegt wat er faalt, en tests worden niet aangepast |
| Partner heeft een oude build | Verbinden kan mislukken (de protocolversie mag omhoog). Het rapport en het protocol zeggen: altijd beide pc's bijwerken |
| Meting zonder chirp-detectie | Resultaat "onbetrouwbaar", met de tip om Sonar en ClearCast uit te zetten en de microfoon dichter bij de oorschelp te houden |
| Audio-herstart tijdens een meting | De meting wordt afgebroken, de gate sluit en de geleerde toestand wordt teruggezet |

## Decisions Log

| ID | Topic | Decision | Rationale | Source | Date |
|---|---|---|---|---|---|
| D1 | Prioriteit | Latency omlaag | Kernbelofte van het project; meetbaar met model en harnas | Interview | 2026-11-17 |
| D2 | Vrijheid | Al het nieuwe gedrag achter schakelaars, standaard uit | De nachtrun kan geen hardware of oren testen; de gebruiker beslist 's ochtends | Interview | 2026-11-17 |
| D3 | Libraries | Nieuwe crates toegestaan met strikte regels (zie Kwaliteitspoorten) | Gebruiker wil bestaande tools benutten; het supply-chain-risico wordt beperkt | Interview | 2026-11-17 |
| D4 | Branch | Branch `claude/nightly-<datum>` met een concept-PR van de nachtrun; de gebruiker merget | De dagelijkse build blijft onaangeroerd; mergen kan op GitHub-web alleen via een PR (gekozen nadat dat bleek) | Interview | 2026-11-17 |
| D5 | Acceptatie | Elke winst van ≥ 0,5 ms telt, ongeacht de tikjes-statistiek; het rapport geeft wel rode vlaggen | De gebruiker hoorde tot nu toe geen tikjes. De ondergrens van 0,5 ms voorkomt schakelaars zonder merkbaar effect | Interview | 2026-11-17 |
| D6 | Hardware-validatie | Eerst de knop "Rondetijd meten" bouwen | Objectieve meting inclusief draadloze radio's; vergelijk per experiment binnen een minuut | Interview | 2026-11-17 |
| D7 | Planning | Eén nacht (18 nov, 01:30 NL), daarna evalueren | Gebruikslimieten; eerst kijken of het werkt | Interview | 2026-11-17 |
| D8 | Rapportage | Pushmelding, visuele rapportpagina, testprotocol voor de ochtend (plus de PR-tekst) | Keuze van de gebruiker | Interview | 2026-11-17 |
| D9 | Protocol | De protocolversie mag omhoog; de gebruiker werkt altijd beide pc's tegelijk bij | Bij het red team gekozen; vervangt de eerdere regel "alleen als ze elkaar verstaan" (expliciet bevestigd na het wijzen op de tegenstrijdigheid) | Red Team | 2026-11-17 |
| D10 | Bugs | Bugfixes in het standaardgedrag op de nachtbranch, met regressietest, gemarkeerd | Een bekende bug hoort niet standaard te blijven | Interview | 2026-11-17 |
| D11 | Privacy meting | Het vinkje "Andere pc mag wijzigen" is genoeg (geen klik nodig); harde time-out van 10 s, gate alleen open tijdens de chirps, sluit altijd, nooit opgeslagen, melding "Meting bezig" | Red team: risico van een op afstand geopende microfoon. Het advies was toestemming per meting; de gebruiker koos het vinkje en aanvaardt het risico, omdat de chirps hoorbaar zijn in de headset van de gemeten persoon | Red Team | 2026-11-17 |
| D12 | Afbreken | Branch en concept-PR direct aanmaken, na elk onderdeel pushen, plus een controletaak om 07:30 die altijd meldt | Een limiet of crash mag geen lege ochtend opleveren | Red Team | 2026-11-17 |
| D13 | Bewijs | Het model bewijst de winst; het harnas bewaakt alleen "niet slechter" | Het cloud-harnas is te grof voor 0,5 ms | Red Team | 2026-11-17 |
| D14 | Meet-integriteit | Leren van de gate bevriezen en daarna terugzetten; wijzigingen op afstand weigeren tijdens de meting; afbreken bij een audio-herstart | De chirp zou anders de echo-detectie vergiftigen | Red Team | 2026-11-17 |
| D15 | PR-indeling | Eén PR met alles, maar één commit per onderdeel | Keuze van de gebruiker (het advies was twee PR's); experimenten staan toch standaard uit | Red Team | 2026-11-17 |
| D16 | Gemengde versies | Geen extra werk voor half bijgewerkte pc-paren | De gebruiker werkt altijd beide pc's tegelijk bij (zie D9) | Red Team | 2026-11-17 |
| D17 | Nova 5 | Volle inzet, ook zonder bewijs vannacht; varianten gemarkeerd als "onbewezen, test op PC2" | Grootste hefboom (~25 ms). Het red team adviseerde beperkt, de gebruiker koos volle inzet | Red Team | 2026-11-17 |
| D18 | Meetkwaliteit | 5 chirps, mediaan en spreiding; "onbetrouwbaar" bij een zwakke piek of een spreiding van meer dan 2 ms | Headset-processing (Sonar, ClearCast) kan de chirp vervormen | Red Team | 2026-11-17 |

## Dependency Graph & Implementation Order

```
N0 Branch + concept-PR + basismeting (model)
 └─► N1 Rondetijd meten (chirp, kruiscorrelatie, measure_start/stop, gate bevriezen, 10 s time-out, UI-knop)
      ├─► N2 Experimenten-infrastructuur ([experiments] in config, UI-sectie, test voor de config)
      │    ├─► N3 Nova 5-varianten (volle inzet, gemarkeerd als onbewezen)
      │    └─► N4 Software-experimenten (alleen met ≥ 0,5 ms in het model)
      └─► (bugfixes, los, gemarkeerd, wanneer gevonden)
N5 CI-uitslag → rapport (docs/nightly, PR-tekst, visuele pagina, testprotocol) → pushmelding
N6 (07:30, aparte taak) statuscontrole → melding
```

| # | Klaar wanneer |
|---|---|
| N0 | De branch staat op GitHub, de concept-PR bestaat, de basiscijfers staan in `docs/nightly` |
| N1 | Unit tests voor de chirp-detectie (synthetische vertraging, ruis, vervorming), een harnas-scenario dat de rondetijd van de gesimuleerde keten binnen ±1 ms meet, tests voor de time-out en het herstellen van de gate |
| N2 | Een oude config laadt, de experimenten staan uit, en de schakelaars zijn zichtbaar in de UI |
| N3 | Elke variant is te schakelen, logt wat de driver accepteert of weigert, en heeft een beschrijving in het testprotocol |
| N4 | Per experiment model-cijfers oud en nieuw (meerdere seeds), harnas niet slechter, en een rode vlag bij meer tikjes |
| N5 | De PR-tekst is compleet, de pagina is gepubliceerd, en de melding is verstuurd |
