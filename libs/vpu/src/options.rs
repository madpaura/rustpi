//! The `vpu=` boot option: a comma-separated list of words.
//!
//! * `off`: do not take over (the plain simple-framebuffer driver shows the picture).
//! * `test`: the bench self-test (five seconds of a flip every frame) before the desktop starts.
//! * `w0`: flip by switching the OSD's canvas index between two canvases (A.8 method 2)
//!   instead of rewriting its canvas entry (method 1, the default, as Linux does).
//! * `keepmatrix`: leave the OSD colour matrix as found.
//! * `late`: report a flip complete at the vertical sync after the one that wrote it. The
//!   default reports it at the writing sync when the write was seen to land in the blanking
//!   (twice the flip rate for a client that waits for each present). On the bench (BPI-M2 Pro,
//!   720p) the interrupt is entered on line 0 and the write is over on line 0, with the active
//!   picture starting at line 25: the write always lands in the blanking.
//! * `early`: the default, accepted for the time it was not.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Options {
    pub off: bool,
    pub test: bool,
    pub w0: bool,
    pub keep_matrix: bool,
    pub late: bool,
}

/// Parses `value`; the first unknown word, if any, is returned for a warning (the rest still
/// apply).
pub fn parse(value: &str) -> (Options, Option<&str>) {
    let mut o = Options::default();
    let mut unknown = None;
    for w in value.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        match w {
            "off" => o.off = true,
            "test" => o.test = true,
            "w0" => o.w0 = true,
            "keepmatrix" => o.keep_matrix = true,
            "late" => o.late = true,
            "early" => {}
            _ => {
                unknown.get_or_insert(w);
            }
        }
    }
    (o, unknown)
}
