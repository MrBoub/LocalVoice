//! Experiment toggles (night run, spec-nightly.md D2).
//!
//! Every new, unproven behaviour lives behind a field here. All default to
//! OFF, are stored under `[experiments]` in `config.toml`, can only be
//! switched on the local PC (never remotely), and changing one reopens the
//! audio devices so the new behaviour applies immediately.
//!
//! Adding an experiment:
//! 1. add a `pub bool` (or small value) field below, with a doc comment;
//! 2. add an entry to [`LIST`] (label + explanation shown in the window);
//! 3. read the field where the behaviour lives (playout via
//!    [`crate::playout::Playout::set_experiments`], WASAPI via
//!    `WasapiBackend::experiments`, engine via `Engine::experiments()`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Experiments {
    // --- N3 Nova 5 ---
    // Device-opening variants for the Arctis Nova 5 (PC2), see
    // `audio::nova` / `audio::nova_win` and the N3 report. Unproven: test on
    // PC2. The exclusive variants only act when "Lage-latency modus" is on
    // and the standard exclusive attempt failed.
    /// Log a full capability report (formats x modes -> HRESULT) of every
    /// endpoint before it is opened.
    pub nova_diagnose: bool,
    /// Exclusive fallback: every format variant (PCM/EXTENSIBLE, channel
    /// masks, 16/24/32-bit, float, 1/2 ch, 44.1/48/96/32/16 kHz with our own
    /// resampling) and a retry without the GameChat category.
    pub nova_excl_sweep: bool,
    /// Exclusive fallback: larger periods (4..10 ms, default) when the
    /// minimum period is refused; UAC1 oversize-buffer correction.
    pub nova_excl_period_ladder: bool,
    /// Exclusive fallback: timer-driven (push) mode instead of event-driven.
    pub nova_excl_polling: bool,
    /// Shared mode: query the engine period per format and open in the one
    /// with the smallest period.
    pub nova_shared_format_sweep: bool,
    /// Shared mode: AUDCLNT_STREAMOPTIONS_RAW (bypass audio effects/APOs).
    pub nova_shared_raw: bool,
    /// Shared-mode render: write just before the engine's next pass instead
    /// of right after its event (~7 ms fresher audio at a 10 ms period).
    pub nova_shared_late_write: bool,
    /// Open the real headset endpoint instead of a SteelSeries Sonar (or
    /// other virtual) endpoint.
    pub nova_avoid_virtual: bool,
    // --- N4 software ---
    /// Playout: the crossing reserve in the buffer target is
    /// gcd(remote capture period, render period) instead of the smaller
    /// period. With unequal periods the 2 s trough history already sees
    /// every burst/render phase except a lattice step of gcd samples.
    pub lattice_reserve: bool,
    /// Playout: headroom from the recent distribution of dips (largest of
    /// the last 30 s, second-largest of the last 5 min) instead of
    /// bump-on-underrun with a 1 ms / 5 min decay.
    pub stat_headroom: bool,
    /// Capture: turns down steady room noise per frequency band while the
    /// gate is open (`crate::denoise`), without adding delay.
    pub noise_expander: bool,
    /// Capture: a key or mouse click opens the gate briefly instead of for
    /// 200 ms (`crate::gate`).
    pub short_clicks: bool,
    /// Playout: fills a hole in the voice with more of the same voice
    /// instead of silence (`crate::conceal`).
    pub conceal_pitch: bool,
    /// Playout: a much smaller reserve against dropouts, because holes are
    /// filled (includes `conceal_pitch`; goes before `stat_headroom`).
    pub lean_reserve: bool,
}

/// UI description of one experiment.
pub struct ExperimentInfo {
    /// Key in `config.toml` (`[experiments] key = true`).
    pub key: &'static str,
    /// Heading it is listed under (one of [`GROUPS`]).
    pub group: &'static str,
    /// Short Dutch label for the checkbox.
    pub label: &'static str,
    /// Dutch explanation (hover text), incl. what to test and the risk.
    pub description: &'static str,
    pub get: fn(&Experiments) -> bool,
    pub set: fn(&mut Experiments, bool),
}

const DELAY: &str = "Minder vertraging";
const NOISE: &str = "Minder ruis";
const DROPOUTS: &str = "Bij haperingen";
const RESEARCH: &str = "Uitzoekwerk voor de lage-latency modus";

/// Headings in display order.
pub const GROUPS: &[&str] = &[DELAY, NOISE, DROPOUTS, RESEARCH];

/// All experiments, in display order.
pub const LIST: &[ExperimentInfo] = &[
    // --- N3 Nova 5 ---
    ExperimentInfo {
        key: "nova_diagnose",
        group: RESEARCH,
        label: "Apparaatrapport in het log schrijven",
        description: "Onbewezen — test op PC2. Schrijft bij elke (her)start van de audio een volledig \
            rapport van de microfoon en de uitvoer in localvoice.log (regels \"[diag]\"): naam, \
            adapter, Sonar/virtueel, mix- en apparaatformaat, perioden, RAW-ondersteuning, en per \
            formaat (44,1/48/96 kHz, 1/2 kanalen, 16/24/32-bit, float, PCM/EXTENSIBLE) wat de driver \
            in exclusive en gedeelde modus antwoordt, plus echte Initialize-proeven. Risico: het \
            openen duurt ~1 s langer en andere apps op dat apparaat kunnen heel even haperen.",
        get: |e| e.nova_diagnose,
        set: |e, v| e.nova_diagnose = v,
    },
    ExperimentInfo {
        key: "nova_excl_sweep",
        group: RESEARCH,
        label: "Lage latency: alle formaten proberen",
        description: "Onbewezen — test op PC2. Alleen met Lage-latency modus aan en alleen als de \
            normale exclusive-poging mislukt: probeert elk formaat (PCM en EXTENSIBLE, andere \
            kanaalmaskers, 16/24/32-bit, float, mono/stereo, 48/96/44,1/32/16 kHz met eigen \
            omzetting naar 48 kHz) en een poging zonder GameChat-categorie. Het log toont per \
            formaat het antwoord van de driver. Risico: exclusive neemt het hele apparaat; game- en \
            Discord-geluid op die uitgang valt weg. Bij een andere samplerate iets meer CPU.",
        get: |e| e.nova_excl_sweep,
        set: |e, v| e.nova_excl_sweep = v,
    },
    ExperimentInfo {
        key: "nova_excl_period_ladder",
        group: RESEARCH,
        label: "Lage latency: grotere blokken proberen",
        description: "Onbewezen — test op PC2. Alleen met Lage-latency modus aan en als exclusive op \
            de kleinste periode mislukt: probeert 4, 5, 6, 8 en 10 ms en de standaardperiode, en \
            corrigeert een te grote buffer (USB Audio 1.0-apparaten krijgen soms 8x de periode). \
            Exclusive op 10 ms is nog altijd ~5 ms sneller dan gedeeld op 10 ms. Risico: exclusive \
            neemt het hele apparaat; ander geluid op die uitgang valt weg.",
        get: |e| e.nova_excl_period_ladder,
        set: |e, v| e.nova_excl_period_ladder = v,
    },
    ExperimentInfo {
        key: "nova_excl_polling",
        group: RESEARCH,
        label: "Lage latency: eigen timer gebruiken",
        description: "Onbewezen — test op PC2. Alleen met Lage-latency modus aan en als exclusive met \
            events mislukt: opent exclusive zonder event-callback en vult de buffer op een eigen \
            timer (elke halve periode), zoals PortAudio/Reaper dat kunnen. Risico: sommige \
            USB-drivers haperen in deze modus (tikjes); ander geluid op die uitgang valt weg.",
        get: |e| e.nova_excl_polling,
        set: |e, v| e.nova_excl_polling = v,
    },
    ExperimentInfo {
        key: "nova_shared_format_sweep",
        group: DELAY,
        label: "Formaat met de kleinste blokken zoeken",
        description: "Onbewezen — test op PC2. In gedeelde modus vraagt LocalVoice de toegestane \
            engine-perioden op voor meerdere formaten (mixformaat, apparaatformaat, 16-bit, float, \
            mono/stereo) en opent in het formaat met de kleinste periode. Het log toont alle \
            perioden. Waarschijnlijk is alles 10 ms (USB Audio 1.0-driver); dan verandert er niets. \
            Risico: laag.",
        get: |e| e.nova_shared_format_sweep,
        set: |e, v| e.nova_shared_format_sweep = v,
    },
    ExperimentInfo {
        key: "nova_shared_raw",
        group: DELAY,
        label: "Geluidseffecten van Windows overslaan",
        description: "Onbewezen — test op PC2. Opent gedeelde streams met AUDCLNT_STREAMOPTIONS_RAW: \
            Windows slaat de geluidseffecten (APO's, bijv. van SteelSeries of Windows) over. Kan de \
            latency met de verwerkingstijd van die effecten verlagen en soms een kleinere periode \
            geven. Het log meldt of het apparaat RAW ondersteunt. Risico: geen equalizer/surround \
            van de driver op dit geluid; bij weigering valt het terug op normaal.",
        get: |e| e.nova_shared_raw,
        set: |e, v| e.nova_shared_raw = v,
    },
    ExperimentInfo {
        key: "nova_shared_late_write",
        group: DELAY,
        label: "Geluid later afleveren (~7 ms sneller, kans op tikjes)",
        description: "Onbewezen — test op PC2. In gedeelde modus (periode ≥ 5 ms) schrijft LocalVoice \
            het geluid niet direct na het signaal van Windows, maar 3 ms vóór de volgende ronde van \
            de audio-engine. Bij 10 ms scheelt dat ~7 ms vertraging naar de koptelefoon. Risico: \
            wordt de thread te laat wakker, dan hapert het geluid (tikjes); vergelijk de rondetijd \
            en luister.",
        get: |e| e.nova_shared_late_write,
        set: |e, v| e.nova_shared_late_write = v,
    },
    ExperimentInfo {
        key: "nova_avoid_virtual",
        group: DELAY,
        label: "SteelSeries Sonar overslaan",
        description: "Onbewezen — test op PC2. Is het gekozen (of standaard) apparaat een virtueel \
            apparaat zoals \"SteelSeries Sonar - Chat\", dan opent LocalVoice het echte \
            SteelSeries-endpoint (alleen als er precies één is). Sonar voegt eigen buffering toe en \
            exclusive kan daar nooit. Risico: Sonar-instellingen (ChatMix, EQ) gelden niet voor \
            LocalVoice.",
        get: |e| e.nova_avoid_virtual,
        set: |e, v| e.nova_avoid_virtual = v,
    },
    // --- N4 software ---
    ExperimentInfo {
        key: "lattice_reserve",
        group: DELAY,
        label: "Kleinere reserve (~2 ms sneller, kans op tikjes)",
        description: "Jitterbuffer: bij ongelijke mic- en koptelefoonperiodes (bijv. 3 ms mic → 10 ms koptelefoon) \
            houdt de buffer geen hele mic-periode extra reserve aan, maar alleen de ggd van beide periodes \
            (1 ms bij 3 ↔ 10 ms). Model: ~2 ms minder in de richting PC1→PC2. Geen effect bij gelijke periodes. \
            Risico: korte tikjes als de aanvoer onregelmatiger is dan het model denkt; de headroom vangt dat dan op.",
        get: |e| e.lattice_reserve,
        set: |e, v| e.lattice_reserve = v,
    },
    ExperimentInfo {
        key: "conceal_pitch",
        group: DROPOUTS,
        label: "Tikjes wegwerken",
        description: "Een hapering van een paar ms is nu even stil, en dat klinkt als een tikje. \
            Hiermee wordt het gat gevuld door de stem van vlak ervoor te herhalen, zoals \
            telefoonverbindingen doen. Kost geen vertraging. Alleen gemeten met nagebootste spraak: \
            luister of het prettiger klinkt.",
        get: |e| e.conceal_pitch,
        set: |e, v| e.conceal_pitch = v,
    },
    ExperimentInfo {
        key: "lean_reserve",
        group: DROPOUTS,
        label: "Tikjes wegwerken + kleine reserve",
        description: "Vult gaten op zoals hierboven, en houdt daarom veel minder geluid achter de hand: \
            zoveel dat er hooguit een paar gaatjes per minuut vallen. Model: 2 à 3 ms sneller, en 5 tot \
            12 ms als de draadloze microfoon van de ander hapert (Headroom in de statistieken boven 0). \
            Zet het aan op de pc die luistert. Na een gesprek zonder dit experiment staat bij \
            Statistieken wat het zou schelen.",
        get: |e| e.lean_reserve,
        set: |e, v| e.lean_reserve = v,
    },
    ExperimentInfo {
        key: "stat_headroom",
        group: DROPOUTS,
        label: "Sneller terug naar kort na een hapering",
        description: "Jitterbuffer: de extra reserve na dips (draadloze mic, haperingen) volgt de dips van de \
            laatste minuten: de grootste van de laatste 30 s of de op-één-na-grootste van de laatste 5 min. \
            Eén losse dip kost dan geen uur extra vertraging meer. Risico: meer tikjes als grote dips \
            zelden maar regelmatig komen (elke paar minuten).",
        get: |e| e.stat_headroom,
        set: |e, v| e.stat_headroom = v,
    },
    ExperimentInfo {
        key: "noise_expander",
        group: NOISE,
        label: "Minder ruis terwijl je praat",
        description: "Werkt op jouw microfoon: de ander hoort het verschil. Zolang de gate open staat gaat \
            het geruis van de kamer mee. Dit zet elke toonhoogte waar op dat moment geen stem zit tot 12 dB \
            zachter. Kost geen extra vertraging (RNNoise: 10 ms). Simulatie: ruis tussen woorden 7 tot 9 dB \
            zachter, stem onveranderd. Helpt niet tegen toetsenbord of muisklikken. Risico: de stem kan bij \
            veel ruis iets doffer klinken.",
        get: |e| e.noise_expander,
        set: |e, v| e.noise_expander = v,
    },
    ExperimentInfo {
        key: "short_clicks",
        group: NOISE,
        label: "Toetsenbord en muis minder horen",
        description: "Werkt op jouw microfoon: de ander hoort het verschil. Een toetsaanslag houdt de gate nu \
            200 ms open, dus tijdens het gamen gaat bijna steeds het geruis van de kamer mee. Hiermee sluit \
            hij na een klik vrijwel meteen, en klinkt de klik zelf zachter. Zodra je praat werkt de gate \
            gewoon. Kost geen vertraging. Gemeten met opnames van echte toetsenborden: gate open 86 % → \
            ongeveer 25 % van de tijd. Risico: het begin van een woord kan iets zachter klinken.",
        get: |e| e.short_clicks,
        set: |e, v| e.short_clicks = v,
    },
];

/// The name shown for an experiment.
pub fn label(key: &str) -> &'static str {
    LIST.iter().find(|e| e.key == key).map_or("?", |e| e.label)
}

impl Experiments {
    /// The keys that are on, "a, b", or "geen": for the log, "Statistieken
    /// kopiëren" and the other PC. Only what is on: with every key in it the
    /// status message to the other PC outgrew its packet.
    pub fn summary(&self) -> String {
        let on: Vec<&str> = LIST
            .iter()
            .filter(|e| (e.get)(self))
            .map(|e| e.key)
            .collect();
        if on.is_empty() {
            "geen".into()
        } else {
            on.join(", ")
        }
    }

    /// Switches on the experiments named in `LOCALVOICE_EXPERIMENTS`
    /// (comma-separated keys, or `all`), on top of `self`. A debug hook for
    /// reproducible before/after runs of the latency model and the
    /// self-test harness; unknown keys are reported on stderr. Unset or
    /// empty: `self` unchanged.
    pub fn with_env_overrides(mut self) -> Self {
        let Ok(list) = std::env::var("LOCALVOICE_EXPERIMENTS") else {
            return self;
        };
        self.apply_list(&list);
        self
    }

    /// Switches on every experiment in a comma-separated key list (`all`
    /// = every experiment). Returns the keys that are not known.
    pub fn apply_list(&mut self, list: &str) -> Vec<String> {
        let mut unknown = Vec::new();
        for key in list.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            let mut found = false;
            for info in LIST {
                if key == "all" || key == info.key {
                    (info.set)(self, true);
                    found = true;
                }
            }
            if !found {
                eprintln!("LOCALVOICE_EXPERIMENTS: onbekend experiment '{key}'");
                unknown.push(key.to_string());
            }
        }
        unknown
    }

    /// True if any experiment is switched on.
    pub fn any_on(&self) -> bool {
        LIST.iter().any(|e| (e.get)(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_experiment_is_shown_somewhere() {
        for info in LIST {
            assert!(GROUPS.contains(&info.group), "{}", info.key);
        }
    }

    #[test]
    fn defaults_are_all_off() {
        let e = Experiments::default();
        assert!(!e.any_on());
        for info in LIST {
            assert!(!(info.get)(&e), "{} must default to off", info.key);
        }
    }

    #[test]
    fn every_listed_experiment_round_trips_through_toml() {
        for info in LIST {
            let mut e = Experiments::default();
            (info.set)(&mut e, true);
            assert!((info.get)(&e));
            let text = toml::to_string(&e).unwrap();
            assert!(
                text.contains(info.key),
                "{} not serialised as its key",
                info.key
            );
            let back: Experiments = toml::from_str(&text).unwrap();
            assert_eq!(back, e);
        }
    }

    #[test]
    fn key_list_switches_experiments_on() {
        let mut e = Experiments::default();
        assert!(e.apply_list("").is_empty());
        assert_eq!(e, Experiments::default());
        let mut all = Experiments::default();
        assert!(all.apply_list("all").is_empty());
        for info in LIST {
            assert!((info.get)(&all), "{}", info.key);
            let mut one = Experiments::default();
            assert!(one.apply_list(&format!(" {} ,", info.key)).is_empty());
            assert!((info.get)(&one));
        }
        assert_eq!(e.apply_list("no_such_thing"), vec!["no_such_thing"]);
    }

    #[test]
    fn unknown_and_missing_keys_are_tolerated() {
        // A config written by a newer build (unknown experiment) and one
        // written before experiments existed both load, all off.
        let e: Experiments = toml::from_str("future_experiment = true\n").unwrap();
        assert_eq!(e, Experiments::default());
        let e: Experiments = toml::from_str("").unwrap();
        assert_eq!(e, Experiments::default());
    }
}
