// The frame path a frontend runs per redraw: consume the damage, copy
// the rows it names into a persistent snapshot, styles resolved.
// Each scenario is one kind of change per frame on a styled 120 by 40
// screen. The timed region is the frame work; the input that caused it
// is parsed outside the timer. Rows copied per frame is printed once
// per scenario, since the row building that follows costs per row.

use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, Criterion};

use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::grid::row::Row;
use rio_vt::crosswords::grid::Scroll;
use rio_vt::crosswords::pos::{Column, Line, Pos};
use rio_vt::crosswords::square::{Extras, Square};
use rio_vt::crosswords::style::Style;
use rio_vt::crosswords::{Crosswords, CrosswordsSize};
use rio_vt::event::{TerminalDamage, VoidListener, WindowId};
use rio_vt::performer::handler::Processor;
use rio_vt::selection::SelectionRange;

const COLS: usize = 120;
const ROWS: usize = 40;

type Term = Crosswords<VoidListener>;

#[derive(Default)]
struct Snapshot {
    rows: Vec<Row<Square>>,
    row_styles: Vec<Vec<Style>>,
    extras: rustc_hash::FxHashMap<u16, Extras>,
}

impl Snapshot {
    /// Under the lock: consume the damage and copy the rows it names.
    fn copy(&mut self, cw: &mut Term) -> (TerminalDamage, bool) {
        let damage = cw.peek_damage_event().unwrap_or(TerminalDamage::Noop);
        cw.reset_damage();
        let rotation = cw.snapshot_visible(
            &damage,
            &mut self.rows,
            &mut self.row_styles,
            &mut self.extras,
        );
        (damage, rotation.is_some())
    }

    /// What a renderer does once it has drawn: count and clear the
    /// copied rows' bits.
    fn take_copied(&mut self) -> usize {
        let mut copied = 0;
        for row in &mut self.rows {
            if row.dirty() {
                copied += 1;
                row.set_dirty(false);
            }
        }
        copied
    }
}

fn mark_range(cw: &mut Term, range: &SelectionRange) {
    cw.damage_range_rows(range);
}

fn term() -> (Term, Processor) {
    let mut cw = Crosswords::new(
        CrosswordsSize::new(COLS, ROWS),
        CursorShape::Block,
        VoidListener {},
        WindowId::from(0),
        0,
        2000,
    );
    let mut parser = Processor::default();
    // History to scroll into, then a styled screen: ten runs per row.
    for i in 0..200 {
        parser.advance(&mut cw, format!("history line {i}\r\n").as_bytes());
    }
    parser.advance(&mut cw, b"\x1b[H\x1b[2J");
    for y in 0..ROWS {
        parser.advance(&mut cw, styled_line(y).as_bytes());
    }
    (cw, parser)
}

fn styled_line(y: usize) -> String {
    let mut s = format!("\x1b[{};1H", y + 1);
    for run in 0..10 {
        s += &format!(
            "\x1b[38;5;{}m{:<12}",
            (y * 10 + run) % 256,
            format!("w{y}r{run}")
        );
    }
    s += "\x1b[0m";
    s
}

/// One kind of change per frame. `prepare` applies the change, outside
/// the timer; `frame` is timed.
type Prepare = Box<dyn FnMut(&mut Term, &mut Processor, usize)>;

struct Scenario {
    name: &'static str,
    prepare: Prepare,
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "cursor move",
            prepare: Box::new(|cw, parser, i| {
                let row = 1 + (i * 7) % ROWS;
                parser.advance(cw, format!("\x1b[{row};2H").as_bytes());
            }),
        },
        Scenario {
            // A character written at the cursor, which moves the cursor
            // along the same row. A shell line that is cleared once it
            // has filled up.
            name: "typing one character",
            prepare: Box::new(|cw, parser, i| {
                if i % 100 == 0 {
                    parser.advance(cw, b"\x1b[20;1H\x1b[K");
                }
                parser.advance(cw, b"a");
            }),
        },
        Scenario {
            // An editor moving its cursor to another row and rewriting
            // its status line for the new line number.
            name: "cursor move with a status line",
            prepare: Box::new(|cw, parser, i| {
                let row = 1 + (i * 7) % (ROWS - 1);
                parser.advance(
                    cw,
                    format!("\x1b[{ROWS};1H\x1b[Kline {row}\x1b[{row};2H").as_bytes(),
                );
            }),
        },
        Scenario {
            name: "selection drag one row",
            prepare: Box::new(|cw, _, i| {
                let anchor = Pos::new(Line(5), Column(0));
                let before = Line(6 + (i % 30) as i32);
                let after = Line(6 + ((i + 1) % 30) as i32);
                mark_range(
                    cw,
                    &SelectionRange::new(anchor, Pos::new(before, Column(3)), false),
                );
                mark_range(
                    cw,
                    &SelectionRange::new(anchor, Pos::new(after, Column(3)), false),
                );
            }),
        },
        Scenario {
            name: "search idle with matches",
            prepare: Box::new(|_, _, _| {}),
        },
        Scenario {
            name: "pager reverse scroll in region",
            prepare: Box::new(|cw, parser, i| {
                // Region rows 2 to 39; the cursor sits at its top and a
                // reverse index pushes a new line in.
                parser.advance(
                    cw,
                    format!("\x1b[2;39r\x1b[2;1H\x1bM\x1b[2;1H\x1b[31mline {i}\x1b[0m")
                        .as_bytes(),
                );
            }),
        },
        Scenario {
            name: "full scroll one line",
            prepare: Box::new(|cw, parser, i| {
                parser.advance(
                    cw,
                    format!("\x1b[r\x1b[{ROWS};1H\n{}", styled_line(ROWS - 1)).as_bytes(),
                );
                let _ = i;
            }),
        },
        slow_scroll("slow scroll 1 line per frame", 1),
        slow_scroll("slow scroll 3 lines per frame", 3),
        slow_scroll("slow scroll 10 lines per frame", 10),
        region_scroll("region scroll 1 line per frame", 1),
        region_scroll("region scroll 3 lines per frame", 3),
        Scenario {
            name: "scroll while viewing history",
            prepare: Box::new(|cw, parser, i| {
                if i == 0 {
                    cw.scroll_display(Scroll::Delta(10));
                }
                parser.advance(cw, log_lines(i, 1).as_bytes());
            }),
        },
        Scenario {
            name: "scroll while viewing history at the cap",
            prepare: Box::new(|cw, parser, i| {
                if i == 0 {
                    for k in 0..2100 {
                        parser.advance(cw, format!("\r\nfill {k}").as_bytes());
                    }
                    cw.scroll_display(Scroll::Top);
                }
                parser.advance(cw, log_lines(i, 1).as_bytes());
            }),
        },
        Scenario {
            name: "styled redraw of the whole screen",
            prepare: Box::new(|cw, parser, _| {
                for y in 0..ROWS {
                    parser.advance(cw, styled_line(y).as_bytes());
                }
            }),
        },
    ]
}

fn log_lines(i: usize, n: usize) -> String {
    let mut s = String::new();
    for k in 0..n {
        s += &format!(
            "\n\r\x1b[32m[{:>6}]\x1b[0m compiling crate_{} \x1b[1mok\x1b[0m",
            i * n + k,
            (i + k) % 97
        );
    }
    s
}

fn slow_scroll(name: &'static str, n: usize) -> Scenario {
    Scenario {
        name,
        prepare: Box::new(move |cw, parser, i| {
            if i == 0 {
                parser.advance(cw, format!("\x1b[r\x1b[{ROWS};1H").as_bytes());
            }
            parser.advance(cw, log_lines(i, n).as_bytes());
        }),
    }
}

fn region_scroll(name: &'static str, n: usize) -> Scenario {
    Scenario {
        name,
        prepare: Box::new(move |cw, parser, i| {
            if i == 0 {
                parser.advance(
                    cw,
                    format!(
                        "\x1b[{ROWS};1H\x1b[7mstatus\x1b[0m\x1b[1;{}r\x1b[{};1H",
                        ROWS - 1,
                        ROWS - 1
                    )
                    .as_bytes(),
                );
            }
            parser.advance(cw, log_lines(i, n).as_bytes());
        }),
    }
}

fn bench(c: &mut Criterion) {
    for mut scenario in scenarios() {
        let (mut cw, mut parser) = term();
        let mut snap = Snapshot::default();
        snap.copy(&mut cw);
        snap.take_copied();

        // Rows copied per frame, over a hundred frames.
        let mut copied = 0usize;
        let mut full = 0usize;
        let mut rotated = 0usize;
        for i in 0..100 {
            (scenario.prepare)(&mut cw, &mut parser, i);
            let (damage, rotation) = snap.copy(&mut cw);
            full += matches!(damage, TerminalDamage::Full) as usize;
            rotated += rotation as usize;
            copied += snap.take_copied();
        }
        eprintln!(
            "{}: {:.1} rows copied per frame, {full} of 100 frames full, {rotated} rotated",
            scenario.name,
            copied as f64 / 100.0
        );

        c.bench_function(scenario.name, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for i in 0..iters as usize {
                    (scenario.prepare)(&mut cw, &mut parser, i);
                    let start = Instant::now();
                    snap.copy(&mut cw);
                    total += start.elapsed();
                    snap.take_copied();
                }
                total
            })
        });
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
