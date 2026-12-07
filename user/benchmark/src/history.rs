//! The last result of every measurement, kept between runs (`/data/bench/results.tsv` in the
//! app) in the same `R` record format `bench --progress` prints, and the comparison of a new
//! result with it.

use alloc::string::String;
use alloc::vec::Vec;

use crate::proto::{Record, parse};

/// One remembered result.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub group: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
}

/// The remembered results, in the order they were first measured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub entries: Vec<Entry>,
}

impl History {
    /// Reads a saved file; lines that are not `R` records are ignored.
    pub fn parse(text: &str) -> History {
        let mut h = History::default();
        for l in text.lines() {
            if let Some(Record::Result {
                group,
                name,
                value,
                unit,
            }) = parse(l)
            {
                h.set(group, name, value, unit);
            }
        }
        h
    }

    /// The file's text.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for e in &self.entries {
            s.push_str(&alloc::format!(
                "R\t{}\t{}\t{}\t{}\n",
                e.group,
                e.name,
                e.value,
                e.unit
            ));
        }
        s
    }

    /// The remembered value of a measurement, if its unit is still the same.
    pub fn get(&self, group: &str, name: &str, unit: &str) -> Option<f64> {
        self.entries
            .iter()
            .find(|e| e.group == group && e.name == name && e.unit == unit)
            .map(|e| e.value)
    }

    /// Remembers a result (replacing the last one of the same measurement).
    pub fn set(&mut self, group: &str, name: &str, value: f64, unit: &str) {
        match self
            .entries
            .iter_mut()
            .find(|e| e.group == group && e.name == name)
        {
            Some(e) => {
                e.value = value;
                e.unit = String::from(unit);
            }
            None => self.entries.push(Entry {
                group: String::from(group),
                name: String::from(name),
                value,
                unit: String::from(unit),
            }),
        }
    }
}

/// Whether a larger value is better in `unit`: rates are, times are not.
pub fn higher_is_better(unit: &str) -> bool {
    !matches!(unit, "ns" | "us" | "ms" | "s")
}

/// How `now` compares with `before`: the change in percent (positive = larger) and whether
/// it is an improvement. `None` without a usable previous value.
pub fn change(now: f64, before: f64, unit: &str) -> Option<(f64, bool)> {
    if !(before.is_finite() && now.is_finite()) || before <= 0.0 {
        return None;
    }
    let pct = (now - before) / before * 100.0;
    Some((pct, (pct > 0.0) == higher_is_better(unit)))
}

/// Changes smaller than this (percent) are noise between runs: shown, but not coloured.
pub const NOISE_PCT: f64 = 3.0;
