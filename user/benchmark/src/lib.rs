//! The Benchmark app's logic, independent of the kernel: reading `bench --progress` records
//! ([`proto`]), the state of a run and its progress ([`run`]), the last results kept in a file
//! and the comparison with them ([`history`]), and the results table ([`table`]). `no_std` +
//! `alloc`, pure (no syscalls): the app feeds it bytes; `cargo test -p benchmark` runs it on
//! the host.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod history;
pub mod proto;
pub mod run;
pub mod table;

#[cfg(test)]
mod tests;

/// The groups `bench` knows, in its order: (key, title).
pub const GROUPS: [(&str, &str); 7] = [
    ("cpu", "CPU"),
    ("mem", "Memory"),
    ("sys", "System"),
    ("disk", "Disk"),
    ("net", "Network"),
    ("crypto", "Crypto"),
    ("gfx", "Graphics"),
];

/// The title of group `key` (the key itself if unknown).
pub fn title(key: &str) -> &str {
    GROUPS
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(key, |(_, t)| t)
}

/// A value with the precision `bench` prints: 3 significant digits or more.
pub fn fmt_value(v: f64) -> alloc::string::String {
    if v >= 100.0 {
        alloc::format!("{v:.0}")
    } else if v >= 10.0 {
        alloc::format!("{v:.1}")
    } else {
        alloc::format!("{v:.2}")
    }
}
