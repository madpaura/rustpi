//! `bench --progress` records (`user/bench/src/main.rs` writes them): one per line, fields
//! separated by tabs.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Record<'a> {
    /// `H text`: the machine and build the numbers belong to.
    Header(&'a str),
    /// `P group=expected...`: the groups that will run and how many results each gives.
    Plan(Vec<(&'a str, u32)>),
    /// `G group`: a group starts.
    Begin(&'a str),
    /// `R group name value unit`.
    Result {
        group: &'a str,
        name: &'a str,
        value: f64,
        unit: &'a str,
    },
    /// `N group text`.
    Note { group: &'a str, text: &'a str },
    /// `F group ok|stopped` / `F group error text`.
    End {
        group: &'a str,
        outcome: Outcome<'a>,
    },
    /// `D count seconds stopped|done`.
    Done {
        count: u32,
        secs: f64,
        stopped: bool,
    },
}

/// How a group ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome<'a> {
    /// Every measurement was made.
    Ok,
    /// Ctrl-C cut it short.
    Stopped,
    Failed(&'a str),
}

/// One line (without its line break); `None` for anything else (a program's stray output).
pub fn parse(line: &str) -> Option<Record<'_>> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let (tag, rest) = line.split_once('\t')?;
    let mut f = rest.split('\t');
    Some(match tag {
        "H" => Record::Header(rest),
        "P" => Record::Plan(
            rest.split('\t')
                .map(|p| {
                    let (g, n) = p.split_once('=')?;
                    Some((g, n.parse().ok()?))
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        "G" => Record::Begin(rest),
        "R" => {
            let (group, name, value, unit) = (f.next()?, f.next()?, f.next()?, f.next()?);
            let value: f64 = value.parse().ok()?;
            if !value.is_finite() || f.next().is_some() {
                return None;
            }
            Record::Result {
                group,
                name,
                value,
                unit,
            }
        }
        "N" => {
            let (group, text) = rest.split_once('\t')?;
            Record::Note { group, text }
        }
        "F" => {
            let (group, status) = rest.split_once('\t')?;
            Record::End {
                group,
                outcome: match status {
                    "ok" => Outcome::Ok,
                    "stopped" => Outcome::Stopped,
                    s => Outcome::Failed(s.strip_prefix("error ").unwrap_or(s)),
                },
            }
        }
        "D" => {
            let (count, secs, how) = (f.next()?, f.next()?, f.next()?);
            Record::Done {
                count: count.parse().ok()?,
                secs: secs.parse().ok()?,
                stopped: how == "stopped",
            }
        }
        _ => return None,
    })
}

/// Splits a byte stream into lines (a line may arrive in pieces). Lines longer than
/// [`LineBuf::MAX`] are cut there.
#[derive(Default)]
pub struct LineBuf {
    pending: Vec<u8>,
}

impl LineBuf {
    pub const MAX: usize = 4096;

    /// Adds bytes; calls `f` with each complete line (lossy UTF-8).
    pub fn push(&mut self, bytes: &[u8], mut f: impl FnMut(&str)) {
        for &b in bytes {
            if b == b'\n' || self.pending.len() >= Self::MAX {
                let line = String::from_utf8_lossy(&self.pending).into_owned();
                self.pending.clear();
                f(&line);
                if b == b'\n' {
                    continue;
                }
            }
            self.pending.push(b);
        }
    }

    /// The last line, if the stream ended without a line break.
    pub fn finish(&mut self, mut f: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&self.pending).into_owned();
            self.pending.clear();
            f(&line);
        }
    }
}
