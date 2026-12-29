// Column resize by one step on a full scrollback, the per-frame work of
// a window drag while output streams. Before each timed step one new
// line of the case's shape is printed (untimed), so rows written since
// the last resize are part of every step. The opposite step that
// restores the width also runs outside the timer.
//
// Content shapes:
// - plain: short lines, no erase.
// - el: short lines ending in ESC[K, the common shell/CLI shape.
// - el_bg: same with a colored background, so the erase writes
//   non-default blanks.
// - wrapped: lines longer than the screen, so every step reflows.
//
// The el_stream group feeds the ESC[K line shape at the scrollback cap,
// where every linefeed recycles a row through Row::reset.

use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, Criterion, Throughput};

use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::{Crosswords, CrosswordsSize};
use rio_vt::event::{VoidListener, WindowId};
use rio_vt::performer::handler::Processor;

const COLS: usize = 120;
const ROWS: usize = 40;

type Term = Crosswords<VoidListener>;

#[derive(Clone, Copy)]
enum Shape {
    Plain,
    El,
    ElBg,
    Wrapped,
}

impl Shape {
    fn name(self) -> &'static str {
        match self {
            Shape::Plain => "plain",
            Shape::El => "el",
            Shape::ElBg => "el_bg",
            Shape::Wrapped => "wrapped",
        }
    }

    fn line(self, i: usize, out: &mut String) {
        use std::fmt::Write;
        match self {
            Shape::Plain => {
                let _ = write!(out, "line {i} compiling crate v0.1.0\r\n");
            }
            Shape::El => {
                let _ = write!(out, "line {i} compiling crate v0.1.0\x1b[K\r\n");
            }
            Shape::ElBg => {
                let _ = write!(out, "\x1b[44mline {i} compiling crate\x1b[K\x1b[0m\r\n");
            }
            Shape::Wrapped => {
                let _ = write!(out, "line {i} ");
                for k in 0..190 {
                    out.push((b'a' + (k % 26) as u8) as char);
                }
                out.push_str("\r\n");
            }
        }
    }
}

fn term(history: usize, shape: Shape) -> (Term, Processor) {
    let mut cw = Crosswords::new(
        CrosswordsSize::new(COLS, ROWS),
        CursorShape::Block,
        VoidListener {},
        WindowId::from(0),
        0,
        history,
    );
    let mut parser = Processor::default();
    let mut buf = String::with_capacity(1 << 20);
    let lines = history + ROWS;
    for i in 0..lines {
        shape.line(i, &mut buf);
        if buf.len() > (1 << 20) - 512 {
            parser.advance(&mut cw, buf.as_bytes());
            buf.clear();
        }
    }
    parser.advance(&mut cw, buf.as_bytes());
    (cw, parser)
}

fn size(cols: usize) -> CrosswordsSize {
    CrosswordsSize::new(cols, ROWS)
}

fn bench_resize(c: &mut Criterion) {
    let mut group = c.benchmark_group("resize");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));

    for &history in &[10_000usize, 100_000] {
        for shape in [Shape::Plain, Shape::El, Shape::ElBg, Shape::Wrapped] {
            let (mut cw, mut parser) = term(history, shape);
            let mut line = String::new();
            let mut n = history + ROWS;
            let mut feed = |cw: &mut Term, parser: &mut Processor| {
                line.clear();
                shape.line(n, &mut line);
                n += 1;
                parser.advance(cw, line.as_bytes());
            };
            let tag = format!("{}_{}k", shape.name(), history / 1000);

            group.bench_function(format!("shrink_1col/{tag}"), |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        feed(&mut cw, &mut parser);
                        let start = Instant::now();
                        cw.resize(size(COLS - 1));
                        total += start.elapsed();
                        cw.resize(size(COLS));
                    }
                    total
                })
            });

            group.bench_function(format!("grow_1col/{tag}"), |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        cw.resize(size(COLS - 1));
                        feed(&mut cw, &mut parser);
                        let start = Instant::now();
                        cw.resize(size(COLS));
                        total += start.elapsed();
                    }
                    total
                })
            });
        }
    }
    group.finish();
}

fn bench_el_stream(c: &mut Criterion) {
    let mut group = c.benchmark_group("el_stream");
    group.sample_size(20);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));

    for shape in [Shape::Plain, Shape::El, Shape::ElBg] {
        let mut chunk = String::new();
        for i in 0..20_000 {
            shape.line(i, &mut chunk);
        }
        let (mut cw, mut parser) = term(2_000, shape);
        group.throughput(Throughput::Bytes(chunk.len() as u64));
        group.bench_function(shape.name(), |b| {
            b.iter(|| parser.advance(&mut cw, chunk.as_bytes()))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_resize, bench_el_stream);
criterion_main!(benches);
