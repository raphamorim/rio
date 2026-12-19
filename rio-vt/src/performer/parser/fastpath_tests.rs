use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Ev {
    Print(char),
    PrintStr(String),
    PrintCps(Vec<u32>),
    Execute(u8),
    Hook(Vec<Vec<u16>>, Vec<u8>, bool, char),
    Put(u8),
    PutSlice(Vec<u8>),
    Unhook,
    Osc(Vec<Vec<u8>>, bool),
    Csi(Vec<Vec<u16>>, Vec<u8>, bool, char),
    Esc(Vec<u8>, bool, u8),
    SosStart,
    SosPut(Vec<u8>),
    SosEnd,
    PmStart,
    PmPut(Vec<u8>),
    PmEnd,
    ApcStart,
    ApcPut(Vec<u8>),
    ApcEnd,
}

#[derive(Default)]
struct Recorder(Vec<Ev>);

impl Perform for Recorder {
    fn print(&mut self, c: char) {
        self.0.push(Ev::Print(c));
    }
    fn print_str(&mut self, s: &str) {
        self.0.push(Ev::PrintStr(s.to_owned()));
    }
    fn print_codepoints(&mut self, cps: &[u32]) {
        self.0.push(Ev::PrintCps(cps.to_vec()));
    }
    fn execute(&mut self, byte: u8) {
        self.0.push(Ev::Execute(byte));
    }
    fn hook(&mut self, params: &Params, intermediates: &[u8], ignore: bool, c: char) {
        let params = params.iter().map(|p| p.to_vec()).collect();
        self.0
            .push(Ev::Hook(params, intermediates.to_vec(), ignore, c));
    }
    fn put(&mut self, byte: u8) {
        self.0.push(Ev::Put(byte));
    }
    fn put_slice(&mut self, bytes: &[u8]) {
        self.0.push(Ev::PutSlice(bytes.to_vec()));
    }
    fn unhook(&mut self) {
        self.0.push(Ev::Unhook);
    }
    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        let params = params.iter().map(|p| p.to_vec()).collect();
        self.0.push(Ev::Osc(params, bell_terminated));
    }
    fn csi_dispatch(
        &mut self,
        params: &Params,
        intermediates: &[u8],
        ignore: bool,
        c: char,
    ) {
        let params = params.iter().map(|p| p.to_vec()).collect();
        self.0
            .push(Ev::Csi(params, intermediates.to_vec(), ignore, c));
    }
    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        self.0.push(Ev::Esc(intermediates.to_vec(), ignore, byte));
    }
    fn sos_start(&mut self) {
        self.0.push(Ev::SosStart);
    }
    fn sos_put_slice(&mut self, bytes: &[u8]) {
        self.0.push(Ev::SosPut(bytes.to_vec()));
    }
    fn sos_put(&mut self, byte: u8) {
        self.0.push(Ev::SosPut(vec![byte]));
    }
    fn sos_end(&mut self) {
        self.0.push(Ev::SosEnd);
    }
    fn pm_start(&mut self) {
        self.0.push(Ev::PmStart);
    }
    fn pm_put_slice(&mut self, bytes: &[u8]) {
        self.0.push(Ev::PmPut(bytes.to_vec()));
    }
    fn pm_put(&mut self, byte: u8) {
        self.0.push(Ev::PmPut(vec![byte]));
    }
    fn pm_end(&mut self) {
        self.0.push(Ev::PmEnd);
    }
    fn apc_start(&mut self) {
        self.0.push(Ev::ApcStart);
    }
    fn apc_put_slice(&mut self, bytes: &[u8]) {
        self.0.push(Ev::ApcPut(bytes.to_vec()));
    }
    fn apc_put(&mut self, byte: u8) {
        self.0.push(Ev::ApcPut(vec![byte]));
    }
    fn apc_end(&mut self) {
        self.0.push(Ev::ApcEnd);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// The events, the state at the end, and the sequence open after each
/// read (`open_string`, which a checkpoint goes by).
fn run(
    input: &[u8],
    cuts: &[usize],
    reference: bool,
) -> (Vec<Ev>, State, Vec<Option<OpenString>>) {
    let mut parser = Parser::new();
    let mut rec = Recorder::default();
    let mut open = Vec::new();
    let mut start = 0;
    for &end in cuts.iter().chain(std::iter::once(&input.len())) {
        let slice = &input[start..end];
        if reference {
            parser.advance_reference(&mut rec, slice);
        } else {
            parser.advance(&mut rec, slice);
        }
        open.push(parser.open_string());
        start = end;
    }
    (rec.0, parser.state, open)
}

fn random_cuts(rng: &mut Rng, len: usize) -> Vec<usize> {
    if len < 2 {
        return Vec::new();
    }
    let mut cuts: Vec<usize> =
        (0..rng.below(8)).map(|_| 1 + rng.below(len - 1)).collect();
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

fn assert_equivalent(input: &[u8], cuts: &[usize]) {
    let fast = run(input, cuts, false);
    let reference = run(input, cuts, true);
    if fast != reference {
        let first = fast
            .0
            .iter()
            .zip(reference.0.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(fast.0.len().min(reference.0.len()));
        panic!(
            "divergence at event {first}\ninput {:?}\ncuts {cuts:?}\nfast {:?}\nref  {:?}\nstates {:?} vs {:?}\nopen {:?} vs {:?}",
            String::from_utf8_lossy(input),
            &fast.0[first.saturating_sub(2)..(first + 3).min(fast.0.len())],
            &reference.0[first.saturating_sub(2)..(first + 3).min(reference.0.len())],
            fast.1,
            reference.1,
            fast.2,
            reference.2,
        );
    }
}

fn check_all_splittings(input: &[u8], rng: &mut Rng, rounds: usize) {
    assert_equivalent(input, &[]);
    for _ in 0..rounds {
        let cuts = random_cuts(rng, input.len());
        assert_equivalent(input, &cuts);
    }
}

const COLS: usize = 120;
const ROWS: usize = 40;

fn repeat_to(line: &str, total: usize) -> Vec<u8> {
    line.repeat(total / line.len() + 1).into_bytes()
}

fn ncurses_sgr0() -> String {
    let mut line = String::new();
    for i in 0..12 {
        line += &format!(
            "\x1b[{};1H\x1b[1m\x1b[3{}mcell{i}\x1b(B\x1b[m \x1b7\x1b[2;3Hx\x1b8\x1bM",
            i + 1,
            i % 8
        );
    }
    line + "\r\n"
}

fn corpora(total: usize) -> Vec<(&'static str, Vec<u8>)> {
    let mut ansi_mixed = String::new();
    for i in 0..10 {
        ansi_mixed += &format!(
            "\x1b[38;5;{}m\x1b[48;5;{}mword{i}\x1b[0m ",
            (i * 37) % 256,
            (i * 53 + 8) % 256
        );
        ansi_mixed += &format!(
            "\x1b[1;38;2;{};{};{}mbold\x1b[0m ",
            (i * 31) % 256,
            (i * 67) % 256,
            (i * 13) % 256
        );
        ansi_mixed += if i % 2 == 1 {
            "\x1b[3mital\x1b[0m "
        } else {
            "\x1b[4munder\x1b[0m "
        };
    }
    ansi_mixed += "\r\n";

    let mut two_styles = String::new();
    for i in 0..30 {
        two_styles += if i % 2 == 0 {
            "\x1b[31mword\x1b[0m "
        } else {
            "\x1b[44mword\x1b[0m "
        };
    }
    two_styles += "\r\n";

    let mut truecolor = String::new();
    for y in 0..ROWS {
        truecolor += &format!("\x1b[{};1H", y + 1);
        for x in 0..COLS {
            let v = (x * 7 + y * 13) % 253;
            let w = (x * 11 + y * 3) % 251;
            truecolor += &format!("\x1b[38;2;{v};{v};{v}m\x1b[48;2;{w};{w};{w}m\u{2580}");
        }
    }

    let mut tui = String::from("\x1b[?2026h\x1b[?25l");
    for y in 0..ROWS {
        tui += &format!("\x1b[{};1H\x1b[K", y + 1);
        tui += &format!(
            "\x1b[1;34m{:>5}\x1b[0m \x1b[32mproc-{y}\x1b[0m  \x1b[38;5;{y}mcpu 12.5%\x1b[0m",
            y * 97
        );
        tui += &format!(
            "\x1b[{};{}H\x1b[7m|\x1b[27m\x1b[2 q\x1b[>4;1m",
            y + 1,
            COLS - 2
        );
    }
    tui += "\x1b[20;10H\x1b[?25h\x1b[?2026l";

    let mut osc = String::new();
    for n in 0..4 {
        osc += "\x1b]133;A\x07\x1b]7;file://localhost/home/user/project\x07";
        osc += "user@host:~/project$ \x1b]133;B\x07ls --hyperlink\r\n";
        osc += "\x1b]2;ls --hyperlink\x07\x1b]133;C\x07";
        for i in 0..8 {
            osc += &format!(
                "\x1b]8;;file://localhost/f_{n}_{i}.rs\x1b\\f_{n}_{i}.rs\x1b]8;;\x1b\\  "
            );
        }
        osc += "\r\n\x1b]133;D;0\x07";
    }

    vec![
        (
            "plain",
            repeat_to(
                "the quick brown fox jumps over the lazy dog 0123456789 lorem ipsum dolor sit amet\r\n",
                total,
            ),
        ),
        ("latin1", repeat_to("déjà vu à côté de l'hôtel, señor Núñez pagó ñandú über straße\r\n", total)),
        ("cyrillic", repeat_to("Съешь же ещё этих мягких французских булок 0123456789\r\n", total)),
        ("cjk", repeat_to("日本語のテキストを端末に表示する。中文字符宽度为二。한국어 0123\r\n", total)),
        (
            "emoji",
            repeat_to(
                "status: \u{2705} ok \u{1F680} \u{1F44D}\u{1F3FD} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \u{2764}\u{FE0F}\r\n",
                total,
            ),
        ),
        ("ansi_mixed", repeat_to(&ansi_mixed, total)),
        ("ansi_two_styles", repeat_to(&two_styles, total)),
        ("ansi_bare_csi", repeat_to(&format!("{}\r\n", "\x1b[mword ".repeat(30)), total)),
        ("truecolor_unique", repeat_to(&truecolor, total)),
        ("tui_redraw", repeat_to(&tui, total)),
        ("osc_mixed", repeat_to(&osc, total)),
        ("ncurses_sgr0", repeat_to(&ncurses_sgr0(), total)),
    ]
}

#[test]
fn fast_path_matches_reference_on_bench_corpora() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for (name, input) in corpora(48 * 1024) {
        let fast = run(&input, &[], false);
        assert!(fast.1 == State::Ground, "{name} ends mid-sequence");
        check_all_splittings(&input, &mut rng, 6);
        let bytewise: Vec<usize> = (1..input.len().min(8192)).collect();
        assert_equivalent(&input[..input.len().min(8192)], &bytewise);
    }
}

const PIECES: &[&[u8]] = &[
    b"\x1b[",
    b"\x1b[",
    b"\x1b[",
    b"\x1b",
    b"\x1b]",
    b"\x1bP",
    b"\x1b_",
    b"\x1bX",
    b"\x1b^",
    b"\x1b\\",
    b"\x1b(B",
    b"\x1b7",
    b"0",
    b"1",
    b"9",
    b"38",
    b"65535",
    b"65536",
    b"99999",
    b";",
    b";",
    b":",
    b"?",
    b">",
    b"<",
    b"=",
    b" ",
    b"$",
    b"\"",
    b"!",
    b"/",
    b"m",
    b"H",
    b"K",
    b"h",
    b"l",
    b"q",
    b"p",
    b"@",
    b"~",
    b"`",
    b"\x07",
    b"\r",
    b"\n",
    b"\t",
    b"\x00",
    b"\x08",
    b"\x0e",
    b"\x17",
    b"\x18",
    b"\x19",
    b"\x1a",
    b"\x1c",
    b"\x1f",
    b"\x7f",
    b"\x80",
    b"\x9b",
    b"\x9c",
    b"\x9f",
    b"\xa0",
    b"\xc3",
    b"\xa9",
    b"\xe2\x96",
    b"\x80",
    b"\xf0\x9f\x98\x80",
    "é".as_bytes(),
    "日".as_bytes(),
    b"\xff",
    b"\xc0\xaf",
    b"abc",
    b"word ",
    b"x",
];

fn random_input(rng: &mut Rng) -> Vec<u8> {
    let mut out = Vec::new();
    let pieces = 1 + rng.below(80);
    for _ in 0..pieces {
        match rng.below(10) {
            0 => {
                out.extend_from_slice(b"\x1b[");
                if rng.below(3) == 0 {
                    out.push(*rng.pick(b"?><="));
                }
                for _ in 0..rng.below(40) {
                    out.extend_from_slice(rng.pick(&[
                        b"1" as &[u8],
                        b"23",
                        b"65535",
                        b"70000",
                        b";",
                        b":",
                        b"",
                    ]));
                }
                if rng.below(4) == 0 {
                    for _ in 0..rng.below(6) {
                        out.push(*rng.pick(b" $\"!#"));
                    }
                }
                out.push(*rng.pick(b"mHKJhlqpr@~\x18\x1a\x1b?;\x7f\x05\x80"));
            }
            1 => {
                let len = rng.below(64);
                out.extend((0..len).map(|_| (rng.next() & 0xFF) as u8));
            }
            _ => out.extend_from_slice(rng.pick(PIECES)),
        }
    }
    out
}

#[test]
fn fast_path_matches_reference_on_random_input() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..20_000 {
        let input = random_input(&mut rng);
        check_all_splittings(&input, &mut rng, 3);
        if input.len() <= 256 {
            let bytewise: Vec<usize> = (1..input.len()).collect();
            assert_equivalent(&input, &bytewise);
        }
    }
}

#[test]
fn fast_path_edge_cases() {
    let cases: &[&[u8]] = &[
        b"\x1b[",
        b"\x1b",
        b"a\x1b[3",
        b"\x1b[1;2",
        b"\x1b[?25",
        b"\x1b[ ",
        b"\x1b[38:2:1:2:3m",
        b"\x1b[1\r\n2m",
        b"\x1b[1\x182m",
        b"\x1b[1\x1a2m",
        b"\x1b[1\x1b[2m",
        b"\x1b[1\x7f2m",
        b"\x1b[1?2m",
        b"\x1b[1 2m",
        b"\x1b[1 ;m",
        b"\x1b[?1;?2h",
        b"\x1b[    q",
        b"\x1b[!p",
        b"\x1b[\x9cm",
        b"\x1b[1\xc3\xa9m",
        b"\xc3\x1b[m\xa9",
        b"\xe2\x96\x1b[mx",
        b"x\xe2\x96",
        b"\x1b[m\x1b[1m\x1b[2m\x1b[3mabc",
        b"\x1b[0;1;2;3;4;5;6;7;8;9;10;11;12;13;14;15;16;17;18;19;20;21;22;23;24;25;26;27;28;29;30;31;32;33;34m",
        b"\x1b[0:1:2:3:4:5:6:7:8:9:10:11:12:13:14:15:16:17:18:19:20:21:22:23:24:25:26:27:28:29:30:31:32:33m",
        b"\x1b[;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;m",
        b"\x1b[99999999999999m",
        b"\x1b]0;t\x07\x1b[1mx",
        b"\x1bP1;2|data\x1b\\\x1b[m",
        b"\xc2\x85\x1b[m",
        b"\xc0\x80\x1b[m",
        b"\xc1\xbf\x1b[m",
        b"\xf5\x80\x80\x80\x1b[m",
        b"\xf7\xbf\xbf\xbf\x1b[m",
        b"\xf8\x88\x80\x80\x80\x1b[m",
        b"\xff\x1b[m",
        b"\xc3\xc3\x1b[m",
        b"\xe2\x96\xc0\x1b[m",
        b"\xc2\xa0\x1b[m",
        b"\xed\xa0\x80\x1b[m",
        b"\xed\x9f\xbf\x1b[m",
        b"\xe0\x80\x80\x1b[m",
        b"\xe0\xa0\x80\x1b[m",
        b"\xf0\x8f\xbf\xbf\x1b[m",
        b"\xf4\x90\x80\x80\x1b[m",
        b"\xf4\x8f\xbf\xbf\x1b[m",
        b"\xe2\x96\x80\xe2\x96\x80\x1b[m",
        b"\xe2\x96\x80a\x1b[m",
        b"\xe2\x96\x1b[m",
        b"\xe2\x1b[m",
        b"\x1b(B\x1b)0\x1b(\x1b[mx",
        b"\x1b !G\x1b#8\x1b7\x1b8",
        b"\x1b\x1b[m\x1b\x18x\x1b\x07",
        b"\x1b]0;t\x1b\\x\x1b]0;u\x1b[1mx",
        b"\x1b]8;;http://a\x1b\\b\x1b]8;;\x1b\\",
        b"\x1b]0;t\x18x\x1b]0;u\x1a\x1b]0;v",
        b"\x1b_Gx\x1b\\\x1bXs\x1b\\\x1b^p\x07\x1bPq#\x1b\\",
    ];
    let mut rng = Rng(42);
    for case in cases {
        check_all_splittings(case, &mut rng, 16);
        let bytewise: Vec<usize> = (1..case.len()).collect();
        assert_equivalent(case, &bytewise);
    }
}
