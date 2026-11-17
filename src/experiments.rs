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
    /// Playout: the drift controller ignores a dip in a single 0.5 s
    /// window as long as the headroom covers it (steers on the
    /// second-lowest trough of the last 2 s).
    pub robust_trough: bool,
}

/// UI description of one experiment.
pub struct ExperimentInfo {
    /// Key in `config.toml` (`[experiments] key = true`).
    pub key: &'static str,
    /// Short Dutch label for the checkbox.
    pub label: &'static str,
    /// Dutch explanation (hover text), incl. what to test and the risk.
    pub description: &'static str,
    pub get: fn(&Experiments) -> bool,
    pub set: fn(&mut Experiments, bool),
}

/// All experiments, in display order.
pub const LIST: &[ExperimentInfo] = &[
    // --- N4 software ---
    ExperimentInfo {
        key: "lattice_reserve",
        label: "Kleinere kruisreserve bij ongelijke periodes",
        description: "Jitterbuffer: bij ongelijke mic- en koptelefoonperiodes (bijv. 3 ms mic → 10 ms koptelefoon) \
            houdt de buffer geen hele mic-periode extra reserve aan, maar alleen de ggd van beide periodes \
            (1 ms bij 3 ↔ 10 ms). Model: ~2 ms minder in de richting PC1→PC2. Geen effect bij gelijke periodes. \
            Risico: korte tikjes als de aanvoer onregelmatiger is dan het model denkt; de headroom vangt dat dan op.",
        get: |e| e.lattice_reserve,
        set: |e, v| e.lattice_reserve = v,
    },
    ExperimentInfo {
        key: "stat_headroom",
        label: "Statistische headroom",
        description: "Jitterbuffer: de extra reserve na dips (draadloze mic, haperingen) volgt de dips van de \
            laatste minuten: de grootste van de laatste 30 s of de op-één-na-grootste van de laatste 5 min. \
            Eén losse dip kost dan geen uur extra vertraging meer. Risico: meer tikjes als grote dips \
            zelden maar regelmatig komen (elke paar minuten).",
        get: |e| e.stat_headroom,
        set: |e, v| e.stat_headroom = v,
    },
    ExperimentInfo {
        key: "robust_trough",
        label: "Losse dips negeren in de regelaar",
        description: "Jitterbuffer: een losse dip (bijv. een gat in de draadloze mic) die binnen de headroom \
            valt, laat de klokregelaar de buffer niet meer extra vullen; die reserve is er al. \
            Model: ~2 ms minder vertraging met radio-gaten, geen effect zonder headroom. \
            Risico: iets vaker een tikje kort na een groot gat.",
        get: |e| e.robust_trough,
        set: |e, v| e.robust_trough = v,
    },
];

impl Experiments {
    /// "key=aan, key2=uit" — for the log and "Statistieken kopiëren".
    pub fn summary(&self) -> String {
        if LIST.is_empty() {
            return "geen".into();
        }
        LIST.iter()
            .map(|e| format!("{}={}", e.key, if (e.get)(self) { "aan" } else { "uit" }))
            .collect::<Vec<_>>()
            .join(", ")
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
