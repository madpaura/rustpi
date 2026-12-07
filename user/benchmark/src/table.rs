//! The results table: one row per result, with the last run's value and the change.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_ui::{Column, ListModel, Row, Tone};

use crate::history::{NOISE_PCT, change};
use crate::{fmt_value, title};

/// One row, its texts made once (rows are painted often, results arrive rarely).
#[derive(Clone, Debug, PartialEq)]
pub struct ResultRow {
    pub group: String,
    pub name: String,
    pub value: f64,
    pub unit: String,
    pub previous: Option<f64>,
    group_text: &'static str,
    value_text: String,
    previous_text: String,
    change_text: String,
    change_tone: Tone,
}

impl ResultRow {
    pub fn new(group: &str, name: &str, value: f64, unit: &str, previous: Option<f64>) -> Self {
        let (change_text, change_tone) = match previous.and_then(|p| change(value, p, unit)) {
            Some((pct, better)) => (
                alloc::format!("{}{:.1} %", if pct >= 0.0 { "+" } else { "" }, pct),
                if pct.abs() < NOISE_PCT {
                    Tone::Dim
                } else if better {
                    Tone::Success
                } else {
                    Tone::Danger
                },
            ),
            None => (String::new(), Tone::Dim),
        };
        ResultRow {
            group: String::from(group),
            name: String::from(name),
            value,
            unit: String::from(unit),
            previous,
            group_text: crate::GROUPS
                .iter()
                .find(|(k, _)| *k == group)
                .map_or("", |(_, t)| *t),
            value_text: alloc::format!("{} {unit}", fmt_value(value)),
            previous_text: previous
                .map_or(String::new(), |p| alloc::format!("{} {unit}", fmt_value(p))),
            change_text,
            change_tone,
        }
    }

    pub fn value_text(&self) -> &str {
        &self.value_text
    }

    pub fn previous_text(&self) -> &str {
        &self.previous_text
    }

    pub fn change_text(&self) -> &str {
        &self.change_text
    }

    pub fn change_tone(&self) -> Tone {
        self.change_tone
    }
}

/// The results so far.
#[derive(Default)]
pub struct Results {
    pub rows: Vec<ResultRow>,
}

impl Results {
    pub fn columns() -> Vec<Column> {
        alloc::vec![
            Column::fixed("Group", 90),
            Column::flex("Measurement", 1),
            Column::fixed("Result", 130).right(),
            Column::fixed("Last run", 130).right(),
            Column::fixed("Change", 90).right(),
        ]
    }

    /// The group title shown on a row: only on the first row of each group.
    pub fn group_cell(&self, index: usize) -> &str {
        let r = &self.rows[index];
        if index > 0 && self.rows[index - 1].group == r.group {
            ""
        } else if r.group_text.is_empty() {
            title(&r.group)
        } else {
            r.group_text
        }
    }
}

impl ListModel for Results {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let r = &self.rows[index];
        row.cell_tone(self.group_cell(index), Tone::Accent)
            .cell_tone(&r.name, Tone::Normal)
            .cell_tone(&r.value_text, Tone::Normal)
            .cell_tone(&r.previous_text, Tone::Dim)
            .cell_tone(&r.change_text, r.change_tone);
    }
}
