//! Host tests: `cargo test -p benchmark`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_ui::{ListModel, Row, Tone};

use crate::history::{History, change, higher_is_better};
use crate::proto::{LineBuf, Outcome, Record, parse};
use crate::run::{Change, Run, State};
use crate::table::{ResultRow, Results};

/// What `bench --progress --quick cpu disk` prints, shortened (the format is bench's).
const RUN: &str = "H\tRustPi 0.6.2 (abc1234), Raspberry Pi 3 Model B Rev 1.2, 4 CPUs, 876 MiB RAM (841 MiB free)\n\
P\tcpu=7\tdisk=8\n\
G\tcpu\n\
R\tcpu\tSHA-256, 1 core\t27712345.5\tMB/s\n\
N\tcpu\tdeflate: 1024 KiB of text to 178 KiB\n\
R\tcpu\tsort 1024K u32 keys, 1 core\t4.75\tMkeys/s\n\
F\tcpu\tok\n\
G\tdisk\n\
N\tdisk\t/data/tmp/bench.1: 64 MiB file, 1 MiB per call\n\
R\tdisk\tsync after a small change (median)\t5.75\tms\n\
F\tdisk\terror write: Error(NO_SPACE)\n\
D\t3\t12.5\tdone\n";

#[test]
fn every_record_parses() {
    let recs: Vec<Record<'_>> = RUN.lines().map(|l| parse(l).unwrap()).collect();
    assert_eq!(recs.len(), 12);
    assert_eq!(recs[1], Record::Plan(vec![("cpu", 7), ("disk", 8)]));
    assert_eq!(recs[2], Record::Begin("cpu"));
    assert_eq!(
        recs[5],
        Record::Result {
            group: "cpu",
            name: "sort 1024K u32 keys, 1 core",
            value: 4.75,
            unit: "Mkeys/s"
        }
    );
    assert_eq!(
        recs[10],
        Record::End {
            group: "disk",
            outcome: Outcome::Failed("write: Error(NO_SPACE)")
        }
    );
    assert_eq!(
        recs[11],
        Record::Done {
            count: 3,
            secs: 12.5,
            stopped: false
        }
    );
}

#[test]
fn stray_and_damaged_lines_are_ignored() {
    for l in [
        "",
        "bench: 3 results in 1.0 s",
        "R\tcpu\tname\tnot-a-number\tMB/s",
        "R\tcpu\tname\t1.0",
        "R\tcpu\tname\t1.0\tMB/s\textra",
        "R\tcpu\tname\tNaN\tMB/s",
        "R\tcpu\tname\tinf\tMB/s",
        "P\tcpu",
        "P\tcpu=x",
        "D\t1\t2",
        "X\tsomething",
    ] {
        assert_eq!(parse(l), None, "{l:?}");
    }
    assert_eq!(parse("G\tcpu\r"), Some(Record::Begin("cpu")));
}

#[test]
fn lines_arriving_in_pieces() {
    let mut b = LineBuf::default();
    let mut got: Vec<String> = Vec::new();
    for piece in [&b"G\tc"[..], b"pu\nR\tcpu", b"\tx\t1\tns\n\nN"] {
        b.push(piece, |l| got.push(String::from(l)));
    }
    assert_eq!(got, ["G\tcpu", "R\tcpu\tx\t1\tns", ""]);
    b.finish(|l| got.push(String::from(l)));
    assert_eq!(got.last().unwrap(), "N");
    // A line that never ends is cut, not kept forever.
    let mut n = 0;
    b.push(&vec![b'a'; LineBuf::MAX * 2 + 5], |_| n += 1);
    assert_eq!(n, 2);
}

#[test]
fn a_run_follows_the_records() {
    let mut run = Run::new(&["cpu", "disk"]);
    assert_eq!(run.progress(), 0.0);
    let mut results = 0;
    let mut halfway = None;
    for l in RUN.lines() {
        let c = run.apply(parse(l).unwrap());
        if let Change::Result(i, m) = c {
            results += 1;
            assert_eq!(run.groups[i].key, m.group);
        }
        if l == "F\tcpu\tok" {
            halfway = Some(run.progress());
            assert_eq!(run.groups[0].state, State::Done);
            assert_eq!(run.groups[1].state, State::Waiting);
        }
        if l.starts_with("G\tdisk") {
            assert_eq!(run.current().unwrap().key, "disk");
            assert_eq!(run.groups[1].status(), "Running: 0 of 8");
        }
    }
    assert_eq!(results, 3);
    // cpu (7 of 15 expected results) was done halfway.
    let h = halfway.unwrap();
    assert!((h - 7.0 / 15.0).abs() < 1e-6, "{h}");
    assert_eq!(run.groups[0].got, 2);
    assert_eq!(run.groups[0].notes.len(), 1);
    assert_eq!(
        run.failures().collect::<Vec<_>>(),
        [("disk", "write: Error(NO_SPACE)")]
    );
    assert_eq!(run.done, Some((3, 12.5, false)));
    assert_eq!(run.progress(), 1.0);
    assert!(run.header.starts_with("RustPi 0.6.2"));
}

#[test]
fn a_stopped_run_marks_what_did_not_finish() {
    let mut run = Run::new(&["cpu", "mem", "net"]);
    for l in [
        "P\tcpu=2\tmem=4\tnet=3",
        "G\tcpu",
        "R\tcpu\ta\t1\tMB/s",
        "F\tcpu\tok",
        "G\tmem",
        "R\tmem\tb\t2\tGB/s",
    ] {
        run.apply(parse(l).unwrap());
    }
    // Running groups never pass 95 % before their end record.
    assert!(run.groups[1].progress() <= 0.95);
    assert_eq!(
        parse("F\tmem\tstopped"),
        Some(Record::End {
            group: "mem",
            outcome: Outcome::Stopped
        })
    );
    run.apply(parse("F\tmem\tstopped").unwrap());
    // A stopped group shows what it got, not 100 %.
    assert_eq!(run.groups[1].progress(), 0.25);
    run.apply(parse("D\t2\t3.0\tstopped").unwrap());
    let states: Vec<&State> = run.groups.iter().map(|g| &g.state).collect();
    assert_eq!(states, [&State::Done, &State::Stopped, &State::Stopped]);
    assert!(run.done.unwrap().2);
}

#[test]
fn more_results_than_planned_stretch_the_group() {
    let mut run = Run::new(&["gfx"]);
    run.apply(parse("P\tgfx=1").unwrap());
    run.apply(parse("G\tgfx").unwrap());
    for _ in 0..3 {
        run.apply(parse("R\tgfx\tx\t1\tMpx/s").unwrap());
    }
    assert_eq!(run.groups[0].expected, 3);
    // A group that ends without results was skipped (its note says why).
    let mut r2 = Run::new(&["disk"]);
    for l in [
        "P\tdisk=8",
        "G\tdisk",
        "N\tdisk\tskipped: /data/tmp is read-only",
        "F\tdisk\tok",
    ] {
        r2.apply(parse(l).unwrap());
    }
    assert_eq!(r2.groups[0].status(), "Skipped");
    assert_eq!(r2.progress(), 1.0);
    assert!(run.progress() < 1.0);
}

#[test]
fn history_round_trip_and_replacement() {
    let mut h = History::default();
    h.set("cpu", "SHA-256, 1 core", 27.7, "MB/s");
    h.set("disk", "sync after a small change (median)", 5.75, "ms");
    h.set("cpu", "SHA-256, 1 core", 28.1, "MB/s");
    assert_eq!(h.entries.len(), 2);
    let text = h.to_text();
    assert_eq!(History::parse(&text), h);
    assert_eq!(h.get("cpu", "SHA-256, 1 core", "MB/s"), Some(28.1));
    // Another unit is another measurement.
    assert_eq!(h.get("cpu", "SHA-256, 1 core", "GB/s"), None);
    // Other lines in the file are ignored.
    let h2 = History::parse(&alloc::format!("garbage\n{text}D\t1\t1\tdone\n"));
    assert_eq!(h2, h);
}

#[test]
fn better_and_worse_depend_on_the_unit() {
    assert!(higher_is_better("MB/s"));
    assert!(higher_is_better("x"));
    assert!(!higher_is_better("ns"));
    assert!(!higher_is_better("ms"));
    let (pct, better) = change(110.0, 100.0, "MB/s").unwrap();
    assert!((pct - 10.0).abs() < 1e-9 && better);
    let (pct, better) = change(110.0, 100.0, "us").unwrap();
    assert!((pct - 10.0).abs() < 1e-9 && !better);
    assert_eq!(change(1.0, 0.0, "MB/s"), None);
}

#[test]
fn table_rows_show_value_previous_and_change() {
    let mut t = Results::default();
    t.rows.push(ResultRow::new(
        "cpu",
        "SHA-256, 1 core",
        30.0,
        "MB/s",
        Some(25.0),
    ));
    t.rows
        .push(ResultRow::new("cpu", "sort", 4.75, "Mkeys/s", Some(4.8)));
    t.rows.push(ResultRow::new(
        "sys",
        "null system call",
        250.0,
        "ns",
        Some(200.0),
    ));
    t.rows
        .push(ResultRow::new("sys", "new one", 1.0, "ms", None));
    let cells = |i: usize| {
        let r = &t.rows[i];
        [
            String::from(t.group_cell(i)),
            r.name.clone(),
            String::from(r.value_text()),
            String::from(r.previous_text()),
            String::from(r.change_text()),
        ]
    };
    // The list asks the model for every row without trouble.
    for i in 0..t.len() {
        t.row(i, &mut Row::default());
    }
    assert_eq!(
        cells(0),
        [
            "CPU",
            "SHA-256, 1 core",
            "30.0 MB/s",
            "25.0 MB/s",
            "+20.0 %"
        ]
    );
    // The group is named once.
    assert_eq!(cells(1)[0], "");
    assert_eq!(cells(2)[0], "System");
    assert_eq!(t.rows[0].change_tone(), Tone::Success);
    // Within the noise: not coloured.
    assert_eq!(t.rows[1].change_tone(), Tone::Dim);
    // A time that grew is worse.
    assert_eq!(t.rows[2].change_tone(), Tone::Danger);
    assert_eq!(cells(3)[3], "");
    assert_eq!(cells(3)[4], "");
}
