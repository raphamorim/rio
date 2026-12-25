// VT input throughput: where the bytes go when a program floods the
// terminal. Separates the SIMD plain-text path from escape-dense input so
// regressions in either show up on their own.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};

use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::{Crosswords, CrosswordsSize};
use rio_vt::event::{VoidListener, WindowId};
use rio_vt::performer::handler::Processor;

const COLS: usize = 120;
const ROWS: usize = 40;

fn term() -> Crosswords<VoidListener> {
    Crosswords::new(
        CrosswordsSize::new(COLS, ROWS),
        CursorShape::Block,
        VoidListener {},
        WindowId::from(0),
        0,
        2000,
    )
}

fn plain(total: usize) -> Vec<u8> {
    let line =
        "the quick brown fox jumps over the lazy dog 0123456789 lorem ipsum dolor sit amet\r\n";
    line.repeat(total / line.len() + 1).into_bytes()
}

/// Non-ASCII text, mode 2027 on (the default): Latin-1 accents, a
/// two-byte alphabet, wide CJK, and emoji with modifiers and ZWJ
/// sequences. These take the codepoint path, not the ASCII one.
fn text_lines(line: &str, total: usize) -> Vec<u8> {
    let line = format!("{line}\r\n");
    line.repeat(total / line.len() + 1).into_bytes()
}

fn latin1(total: usize) -> Vec<u8> {
    text_lines(
        "déjà vu à côté de l'hôtel, señor Núñez pagó ñandú über straße façade naïve",
        total,
    )
}

fn cyrillic(total: usize) -> Vec<u8> {
    text_lines(
        "Съешь же ещё этих мягких французских булок, да выпей чаю 0123456789",
        total,
    )
}

fn cjk(total: usize) -> Vec<u8> {
    text_lines(
        "日本語のテキストを端末に表示する。中文字符宽度为二。한국어 문장도 포함한다 0123",
        total,
    )
}

fn emoji(total: usize) -> Vec<u8> {
    text_lines(
        "status: \u{2705} ok \u{1F680} deploy \u{1F44D}\u{1F3FD} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \u{1F1E7}\u{1F1F7} done \u{2764}\u{FE0F} \u{1F600}\u{1F601}\u{1F602}",
        total,
    )
}

/// The benchmark suite's ANSI mix: 256-color pairs, truecolor bold,
/// italic/underline toggles, resets between every word.
fn ansi_mixed(total: usize) -> Vec<u8> {
    let mut line = String::new();
    for i in 0..10 {
        line += &format!(
            "\x1b[38;5;{}m\x1b[48;5;{}mword{i}\x1b[0m ",
            (i * 37) % 256,
            (i * 53 + 8) % 256
        );
        line += &format!(
            "\x1b[1;38;2;{};{};{}mbold\x1b[0m ",
            (i * 31) % 256,
            (i * 67) % 256,
            (i * 13) % 256
        );
        line += if i % 2 == 1 {
            "\x1b[3mital\x1b[0m "
        } else {
            "\x1b[4munder\x1b[0m "
        };
    }
    line += "\r\n";
    line.repeat(total / line.len() + 1).into_bytes()
}

/// Same word rhythm, only two styles alternating: isolates SGR parse and
/// dispatch cost from style-table churn.
fn ansi_two_styles(total: usize) -> Vec<u8> {
    let mut line = String::new();
    for i in 0..30 {
        line += if i % 2 == 0 {
            "\x1b[31mword\x1b[0m "
        } else {
            "\x1b[44mword\x1b[0m "
        };
    }
    line += "\r\n";
    line.repeat(total / line.len() + 1).into_bytes()
}

/// Full-screen repaint with a distinct truecolor fg+bg pair on every
/// cell, the half-block gradient shape unthrottled fps benchmarks
/// produce. Every cell interns its own style, so this is the worst case
/// for the style table (memo thrash, table growth toward the id cap)
/// on top of SGR-dense parsing.
fn truecolor_unique(total: usize) -> Vec<u8> {
    let mut out = String::new();
    let mut frame = 0usize;
    while out.len() < total {
        for y in 0..ROWS {
            out += &format!("\x1b[{};1H", y + 1);
            for x in 0..COLS {
                let v = (x * 7 + y * 13 + frame * 31) % 253;
                let w = (x * 11 + y * 3 + frame * 17) % 251;
                out += &format!("\x1b[38;2;{v};{v};{v}m\x1b[48;2;{w};{w};{w}m\u{2580}");
            }
        }
        frame += 1;
    }
    out.into_bytes()
}

/// Escape density without SGR payloads: bare reset sequences between
/// words, measuring the state-machine and dispatch floor.
fn ansi_bare_csi(total: usize) -> Vec<u8> {
    let mut line = String::new();
    for _ in 0..30 {
        line += "\x1b[mword ";
    }
    line += "\r\n";
    line.repeat(total / line.len() + 1).into_bytes()
}

/// Full-screen TUI repaint in the vim/htop/btop shape: synchronized
/// output, cursor hidden during the frame, absolute positioning, erase
/// to end of line, a few SGR runs per row, then cursor restore.
fn tui_redraw(total: usize) -> Vec<u8> {
    let mut out = String::new();
    let mut frame = 0usize;
    while out.len() < total {
        out += "\x1b[?2026h\x1b[?25l";
        for y in 0..ROWS {
            out += &format!("\x1b[{};1H\x1b[K", y + 1);
            out += &format!(
                "\x1b[1;34m{:>5}\x1b[0m \x1b[32mproc-{}\x1b[0m  ",
                (y * 97 + frame) % 65536,
                y + frame
            );
            out += &format!("\x1b[38;5;{}m", (y + frame) % 256);
            out += "cpu 12.5% mem 3.1% running";
            out += "\x1b[0m";
            out += &format!("\x1b[{};{}H\x1b[7m|\x1b[27m", y + 1, COLS - 2);
        }
        out += &format!("\x1b[{};{}H\x1b[?25h\x1b[?2026l", ROWS / 2, 10);
        frame += 1;
    }
    out.into_bytes()
}

/// Shell-integration and hyperlink traffic: OSC 133 prompt marks, OSC 7
/// cwd, OSC 2 title per command, and an OSC 8 hyperlink per filename
/// (`ls --hyperlink`).
fn osc_mixed(total: usize) -> Vec<u8> {
    let mut out = String::new();
    let mut n = 0usize;
    while out.len() < total {
        out += "\x1b]133;A\x07\x1b]7;file://localhost/home/user/project\x07";
        out += "user@host:~/project$ \x1b]133;B\x07ls --hyperlink\r\n";
        out += "\x1b]2;ls --hyperlink\x07\x1b]133;C\x07";
        for i in 0..8 {
            out += &format!(
                "\x1b]8;;file://localhost/home/user/project/file_{n}_{i}.rs\x1b\\file_{n}_{i}.rs\x1b]8;;\x1b\\  "
            );
        }
        out += "\r\n\x1b]133;D;0\x07";
        n += 1;
    }
    out.into_bytes()
}

/// ncurses-style attribute churn: `tput sgr0` is `ESC ( B ESC [ m`, plus
/// save/restore cursor and reverse index between cursor-addressed cells.
fn ncurses_sgr0(total: usize) -> Vec<u8> {
    let mut line = String::new();
    for i in 0..12 {
        line += &format!(
            "\x1b[{};1H\x1b[1m\x1b[3{}mcell{i}\x1b(B\x1b[m \x1b7\x1b[2;3Hx\x1b8\x1bM",
            i + 1,
            i % 8
        );
    }
    line += "\r\n";
    line.repeat(total / line.len() + 1).into_bytes()
}

/// Sink that counts instead of mutating a grid: parser cost in isolation.
#[derive(Default)]
struct NoopPerform {
    printed: u64,
    csis: u64,
    oscs: u64,
}

impl rio_vt::performer::parser::Perform for NoopPerform {
    fn print(&mut self, _c: char) {
        self.printed += 1;
    }
    fn print_str(&mut self, s: &str) {
        self.printed += s.len() as u64;
    }
    fn print_codepoints(&mut self, codepoints: &[u32]) {
        self.printed += codepoints.len() as u64;
    }
    fn csi_dispatch(
        &mut self,
        _params: &rio_vt::performer::parser::Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) {
        self.csis += 1;
    }
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
        self.oscs += 1;
    }
}

fn bench(c: &mut Criterion) {
    const BYTES: usize = 4 * 1024 * 1024;
    let cases: [(&str, Vec<u8>); 12] = [
        ("plain", plain(BYTES)),
        ("latin1", latin1(BYTES)),
        ("cyrillic", cyrillic(BYTES)),
        ("cjk", cjk(BYTES)),
        ("emoji", emoji(BYTES)),
        ("ansi_mixed", ansi_mixed(BYTES)),
        ("ansi_two_styles", ansi_two_styles(BYTES)),
        ("ansi_bare_csi", ansi_bare_csi(BYTES)),
        ("truecolor_unique", truecolor_unique(BYTES)),
        ("tui_redraw", tui_redraw(BYTES)),
        ("osc_mixed", osc_mixed(BYTES)),
        ("ncurses_sgr0", ncurses_sgr0(BYTES)),
    ];

    let mut group = c.benchmark_group("vt_input");
    group.sample_size(20);
    for (name, bytes) in &cases {
        group.throughput(Throughput::Bytes(bytes.len() as u64));
        group.bench_function(*name, |b| {
            b.iter_batched(
                || (term(), Processor::default()),
                |(mut crosswords, mut processor)| {
                    processor.advance(&mut crosswords, bytes);
                    crosswords
                },
                criterion::BatchSize::LargeInput,
            );
        });
        // The same bytes in the slices of one read (the reader
        // thread's READ_CHUNK) it parses when input piled up while the
        // terminal was busy: the gap to the whole-buffer case is the
        // per-slice cost. Three inputs stand for the rest: plain text, sequences
        // that get cut at slice boundaries, and escape-dense text.
        if matches!(*name, "plain" | "emoji" | "ansi_mixed") {
            group.bench_function(format!("{name}_sliced"), |b| {
                b.iter_batched(
                    || (term(), Processor::default()),
                    |(mut crosswords, mut processor)| {
                        for slice in bytes.chunks(rio_vt::performer::READ_CHUNK) {
                            processor.advance(&mut crosswords, slice);
                        }
                        crosswords
                    },
                    criterion::BatchSize::LargeInput,
                );
            });
        }
        // 1 KiB reads: sequences and codepoints cut at slice boundaries.
        if matches!(*name, "ansi_mixed" | "tui_redraw" | "cjk") {
            group.bench_function(format!("{name}_sliced_1k"), |b| {
                b.iter_batched(
                    || (term(), Processor::default()),
                    |(mut crosswords, mut processor)| {
                        for slice in bytes.chunks(1024) {
                            processor.advance(&mut crosswords, slice);
                        }
                        crosswords
                    },
                    criterion::BatchSize::LargeInput,
                );
            });
        }
        // Parser in isolation: the gap to the full path above is the
        // handler + grid cost.
        group.bench_function(format!("{name}_parser_only"), |b| {
            b.iter_batched(
                || {
                    (
                        rio_vt::performer::parser::Parser::new(),
                        NoopPerform::default(),
                    )
                },
                |(mut parser, mut sink)| {
                    parser.advance(&mut sink, bytes);
                    sink
                },
                criterion::BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
