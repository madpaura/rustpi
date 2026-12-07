//! One run of `bench`: which groups, where each stands, the results so far, overall progress.

use alloc::string::String;
use alloc::vec::Vec;

use crate::proto::{Outcome, Record};

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Planned, not started.
    Waiting,
    Running,
    Done,
    /// Ended with an error (its text).
    Failed(String),
    /// Never finished: the run was stopped (or `bench` ended) first.
    Stopped,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub key: String,
    /// Results it should give (the plan).
    pub expected: u32,
    /// Results it gave.
    pub got: u32,
    pub state: State,
    /// Its notes (what was measured, why something was skipped).
    pub notes: Vec<String>,
}

impl Group {
    /// This group's share done, `0.0..=1.0`.
    pub fn progress(&self) -> f32 {
        match self.state {
            State::Done | State::Failed(_) => 1.0,
            State::Stopped => self.got as f32 / self.expected.max(1) as f32,
            _ if self.expected == 0 => 0.0,
            _ => (self.got as f32 / self.expected as f32).min(0.95),
        }
    }

    /// One short line about where it stands.
    pub fn status(&self) -> String {
        match &self.state {
            State::Waiting => String::from("Waiting"),
            State::Running => alloc::format!("Running: {} of {}", self.got, self.expected),
            State::Done if self.got == 0 => String::from("Skipped"),
            State::Done => alloc::format!(
                "Done: {} result{}",
                self.got,
                if self.got == 1 { "" } else { "s" }
            ),
            State::Failed(_) => String::from("Failed"),
            State::Stopped => String::from("Stopped"),
        }
    }
}

/// A result as it arrived.
#[derive(Clone, Debug, PartialEq)]
pub struct Measured {
    pub group: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
}

/// What a record changed (so the window updates only that).
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Nothing,
    Header,
    /// The groups were (re)planned.
    Plan,
    /// Group `index` changed state or count.
    Group(usize),
    /// A result arrived for group `index` (also its count changed).
    Result(usize, Measured),
    /// The run is over.
    Done,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub header: String,
    pub groups: Vec<Group>,
    pub results: u32,
    /// `bench`'s last record: (results, seconds, stopped).
    pub done: Option<(u32, f64, bool)>,
}

impl Run {
    /// A run about to start with these groups (sizes unknown until `bench`'s plan).
    pub fn new(keys: &[&str]) -> Run {
        let mut r = Run::default();
        for k in keys {
            r.groups.push(Group {
                key: String::from(*k),
                expected: 0,
                got: 0,
                state: State::Waiting,
                notes: Vec::new(),
            });
        }
        r
    }

    fn index(&mut self, key: &str) -> usize {
        match self.groups.iter().position(|g| g.key == key) {
            Some(i) => i,
            None => {
                self.groups.push(Group {
                    key: String::from(key),
                    expected: 0,
                    got: 0,
                    state: State::Waiting,
                    notes: Vec::new(),
                });
                self.groups.len() - 1
            }
        }
    }

    pub fn apply(&mut self, rec: Record<'_>) -> Change {
        match rec {
            Record::Header(h) => {
                self.header = String::from(h);
                Change::Header
            }
            Record::Plan(p) => {
                for (k, n) in p {
                    let i = self.index(k);
                    self.groups[i].expected = n;
                }
                Change::Plan
            }
            Record::Begin(k) => {
                let i = self.index(k);
                self.groups[i].state = State::Running;
                Change::Group(i)
            }
            Record::Result {
                group,
                name,
                value,
                unit,
            } => {
                let i = self.index(group);
                let g = &mut self.groups[i];
                g.got += 1;
                g.expected = g.expected.max(g.got);
                self.results += 1;
                Change::Result(
                    i,
                    Measured {
                        group: String::from(group),
                        name: String::from(name),
                        value,
                        unit: String::from(unit),
                    },
                )
            }
            Record::Note { group, text } => {
                let i = self.index(group);
                self.groups[i].notes.push(String::from(text));
                Change::Group(i)
            }
            Record::End { group, outcome } => {
                let i = self.index(group);
                self.groups[i].state = match outcome {
                    Outcome::Ok => State::Done,
                    Outcome::Stopped => State::Stopped,
                    Outcome::Failed(e) => State::Failed(String::from(e)),
                };
                Change::Group(i)
            }
            Record::Done {
                count,
                secs,
                stopped,
            } => {
                self.done = Some((count, secs, stopped));
                self.finish();
                Change::Done
            }
        }
    }

    /// `bench` ended (with or without its last record): groups not finished are stopped.
    pub fn finish(&mut self) {
        for g in &mut self.groups {
            if matches!(g.state, State::Waiting | State::Running) {
                g.state = State::Stopped;
            }
        }
    }

    /// The whole run's share done, weighted by each group's expected results.
    pub fn progress(&self) -> f32 {
        let total: u32 = self.groups.iter().map(|g| g.expected.max(1)).sum();
        if total == 0 {
            return 0.0;
        }
        let done: f32 = self
            .groups
            .iter()
            .map(|g| g.progress() * g.expected.max(1) as f32)
            .sum();
        (done / total as f32).clamp(0.0, 1.0)
    }

    /// The group running now.
    pub fn current(&self) -> Option<&Group> {
        self.groups.iter().find(|g| g.state == State::Running)
    }

    /// Groups that failed, with their errors.
    pub fn failures(&self) -> impl Iterator<Item = (&str, &str)> {
        self.groups.iter().filter_map(|g| match &g.state {
            State::Failed(e) => Some((g.key.as_str(), e.as_str())),
            _ => None,
        })
    }
}
