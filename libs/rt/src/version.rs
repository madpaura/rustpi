//! The system's version as people see it (`uname -a`, About, Settings): the release number (the
//! workspace version, `rustpi-X.Y.Z` tags) and the git commit it was built from, which xtask
//! passes in `VIBEOS_GIT` (`abc1234`, `abc1234-dirty` with uncommitted changes; absent when
//! built outside a git checkout).
//!
//! [`version!`](crate::version!) reads both in the *calling* crate, so a new commit rebuilds only
//! the programs that show it, not everything that links this runtime.
//!
//! RustPi is a port of vibeOS: [`VIBEOS`] is the upstream release it is based on, shown next to
//! RustPi's own version and credited (with [`VIBEOS_URL`]) in About.

use alloc::format;
use alloc::string::String;

/// The upstream vibeOS release RustPi is based on (the kernel's boot line has a copy).
pub const VIBEOS: &str = "0.1.0";

/// Where vibeOS lives.
pub const VIBEOS_URL: &str = "https://github.com/DimitriFourny/vibeOS";

/// `0.6.0 (abc1234)`, or `0.6.0` without a commit.
pub fn text(version: &str, git: Option<&str>) -> String {
    match git {
        Some(g) if !g.is_empty() => format!("{version} ({g})"),
        _ => String::from(version),
    }
}

/// The version text ([`text`]) of the program that expands it.
#[macro_export]
macro_rules! version {
    () => {
        $crate::version::text(env!("CARGO_PKG_VERSION"), option_env!("VIBEOS_GIT"))
    };
}
