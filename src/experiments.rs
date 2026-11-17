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
    /// Placeholder so the table is never empty in the UI code paths; has no
    /// effect. (Real experiments are added by the night run.)
    #[serde(skip)]
    _reserved: (),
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
pub const LIST: &[ExperimentInfo] = &[];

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
    fn unknown_and_missing_keys_are_tolerated() {
        // A config written by a newer build (unknown experiment) and one
        // written before experiments existed both load, all off.
        let e: Experiments = toml::from_str("future_experiment = true\n").unwrap();
        assert_eq!(e, Experiments::default());
        let e: Experiments = toml::from_str("").unwrap();
        assert_eq!(e, Experiments::default());
    }
}
