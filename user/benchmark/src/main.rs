//! benchmark: the Benchmark app — runs `/bin/bench --progress` and shows its results as they
//! come (window glue in `app`; the record reader, run state, comparison and table model in
//! the library).

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
mod app;

/// Host builds (`cargo test -p benchmark`) only exercise the library.
#[cfg(not(target_os = "none"))]
fn main() {}
