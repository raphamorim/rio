use crate::crosswords::grid::row::SemanticPrompt;
use crate::crosswords::grid::Dimensions;
use crate::crosswords::pos::{Column, Line, Pos};
use crate::crosswords::square::{ContentTag, SemanticContent, Square};
use crate::crosswords::Crosswords;
use crate::event::EventListener;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SemanticState {
    pub content: SemanticContent,
    pub clear_eol: bool,
    pub seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticMark {
    Prompt {
        kind: SemanticPrompt,
        fresh_line: bool,
    },
    FreshLine,
    Input {
        until_eol: bool,
    },
    Output,
    CommandEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandOutput {
    pub prompt: Option<Line>,
    pub output: Option<(Pos, Pos)>,
    pub running: bool,
    pub truncated: bool,
}

#[inline]
fn has_text(cell: Square) -> bool {
    cell.content_tag() == ContentTag::Codepoint && !matches!(cell.c(), '\0' | ' ' | '\t')
}

impl<U: EventListener> Crosswords<U> {
    pub fn semantic_prompt_seen(&self) -> bool {
        self.grid.semantic.seen
    }

    pub fn last_command_output(&self) -> Option<CommandOutput> {
        if !self.grid.semantic.seen
            || self.mode.contains(crate::crosswords::Mode::ALT_SCREEN)
        {
            return None;
        }

        let cursor_line = self.grid.cursor.pos.row;
        let current = self.prompt_start_at_or_above(cursor_line);
        if self.grid.semantic.content == SemanticContent::Output {
            let running = self.command_running(current);
            return self.command_output_from(current, cursor_line, running);
        }

        let (mut current, _) = current?;
        loop {
            let above = current - 1;
            if above < self.grid.topmost_line() {
                return None;
            }
            let prompt = self.prompt_start_at_or_above(above);
            let out = self.command_output_from(prompt, above, false)?;
            let ran = out.output.is_some()
                || prompt.is_some_and(|(line, _)| self.grid.header(line).command_start());
            match prompt {
                Some((line, _)) if !ran => current = line,
                _ => return Some(out),
            }
        }
    }

    pub fn command_output_at(&self, line: Line) -> Option<CommandOutput> {
        if !self.grid.semantic.seen
            || self.mode.contains(crate::crosswords::Mode::ALT_SCREEN)
        {
            return None;
        }
        if line < self.grid.topmost_line() || line > self.grid.bottommost_line() {
            return None;
        }
        let prompt = self.prompt_start_at_or_above(line);
        let current = self.prompt_start_at_or_above(self.grid.cursor.pos.row);
        let running = self.grid.semantic.content == SemanticContent::Output
            && prompt.map(|p| p.0) == current.map(|p| p.0)
            && self.command_running(current);
        self.command_output_from(prompt, line, running)
    }

    fn command_running(&self, prompt: Option<(Line, bool)>) -> bool {
        // `C` flags the prompt's first row. Once that row has left the
        // history, the open command is taken to be this prompt's, as it
        // is when the whole prompt has.
        self.command_started_at.is_some()
            && prompt.is_none_or(|(line, complete)| {
                !complete || self.grid.header(line).command_start()
            })
    }

    pub fn command_output_text(&self, output: &CommandOutput) -> Option<String> {
        let (start, end) = output.output?;
        Some(self.bounds_to_string(start, end))
    }

    fn command_output_from(
        &self,
        prompt: Option<(Line, bool)>,
        within: Line,
        running: bool,
    ) -> Option<CommandOutput> {
        let top = self.grid.topmost_line();
        let (scan_from, from, prompt_line, truncated) = match prompt {
            Some((line, complete)) => {
                (line, self.prompt_begin(line), Some(line), !complete)
            }
            None if self.grid.lines_evicted() > 0 => {
                (top, Pos::new(top, Column(0)), None, true)
            }
            None => return None,
        };
        let limit = self
            .next_prompt_start(scan_from.max(within))
            .map(|next| self.prompt_begin(next));

        Some(CommandOutput {
            prompt: prompt_line,
            output: self.output_bounds(from, limit),
            running,
            truncated,
        })
    }

    fn prompt_begin(&self, line: Line) -> Pos {
        let columns = self.grid.columns();
        let bottom = self.grid.bottommost_line();
        let mut row_line = line;
        loop {
            let row = self.grid.row(row_line);
            if let Some(col) = (0..columns).find(|&col| {
                row[Column(col)].semantic_content() != SemanticContent::Output
            }) {
                return Pos::new(row_line, Column(col));
            }
            if row_line >= bottom || !row[Column(columns - 1)].wrapline() {
                return Pos::new(line, Column(0));
            }
            row_line += 1;
        }
    }

    fn output_bounds(&self, from: Pos, limit: Option<Pos>) -> Option<(Pos, Pos)> {
        let columns = self.grid.columns();
        let last = limit.map_or(self.grid.bottommost_line(), |limit| limit.row);

        let mut start: Option<Pos> = None;
        let mut end = Pos::default();
        'rows: for line in (from.row.0..=last.0).map(Line) {
            let row = self.grid.row(line);
            let col_start = if line == from.row { from.col.0 } else { 0 };
            for col in col_start..columns {
                let pos = Pos::new(line, Column(col));
                if limit.is_some_and(|limit| pos >= limit) {
                    break 'rows;
                }
                let cell = row[Column(col)];
                match cell.semantic_content() {
                    SemanticContent::Prompt | SemanticContent::Input => {
                        if start.is_some() {
                            break 'rows;
                        }
                    }
                    SemanticContent::Output => {
                        if has_text(cell) {
                            start.get_or_insert(pos);
                            end = pos;
                        }
                    }
                }
            }
        }
        let mut start = start?;

        let row = self.grid.row(start.row);
        if (0..start.col.0)
            .all(|col| row[Column(col)].semantic_content() == SemanticContent::Output)
        {
            start.col = Column(0);
        }

        Some((start, end))
    }

    pub(crate) fn prompt_start_at_or_above(&self, line: Line) -> Option<(Line, bool)> {
        let top = self.grid.topmost_line();
        let mark = |line: Line| self.grid.header(line).semantic_prompt();
        let mut line = line;
        while line >= top {
            match mark(line) {
                SemanticPrompt::None => line -= 1,
                SemanticPrompt::Prompt => return Some((line, true)),
                SemanticPrompt::PromptContinuation => {
                    while line > top {
                        match mark(line - 1) {
                            SemanticPrompt::None => return Some((line, true)),
                            SemanticPrompt::Prompt => return Some((line - 1, true)),
                            SemanticPrompt::PromptContinuation => line -= 1,
                        }
                    }
                    return Some((line, self.grid.lines_evicted() == 0));
                }
            }
        }
        None
    }

    fn next_prompt_start(&self, line: Line) -> Option<Line> {
        let bottom = self.grid.bottommost_line();
        let mark = |line: Line| self.grid.header(line).semantic_prompt();
        let mut line = line;
        if mark(line) != SemanticPrompt::None {
            while line < bottom && mark(line + 1) == SemanticPrompt::PromptContinuation {
                line += 1;
            }
        }
        ((line.0 + 1)..=bottom.0)
            .map(Line)
            .find(|&line| mark(line) != SemanticPrompt::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::CursorShape;
    use crate::crosswords::CrosswordsSize;
    use crate::event::{VoidListener, WindowId};
    use crate::performer::handler::Processor;

    fn term(columns: usize, lines: usize, scrollback: usize) -> Crosswords<VoidListener> {
        Crosswords::new(
            CrosswordsSize::new(columns, lines),
            CursorShape::Block,
            VoidListener {},
            WindowId::from(0),
            0,
            scrollback,
        )
    }

    fn feed(cw: &mut Crosswords<VoidListener>, bytes: &str) {
        let bytes = bytes
            .replace("<A>", "\x1b]133;A\x07")
            .replace("<B>", "\x1b]133;B\x07")
            .replace("<I>", "\x1b]133;I\x07")
            .replace("<C>", "\x1b]133;C\x07")
            .replace("<D>", "\x1b]133;D;0\x07")
            .replace("<Ps>", "\x1b]133;P;k=s\x07");
        Processor::default().advance(cw, bytes.as_bytes());
    }

    fn last_text(cw: &Crosswords<VoidListener>) -> Option<String> {
        cw.command_output_text(&cw.last_command_output()?)
    }

    /// Rows carrying a prompt mark, oldest first.
    fn marks(cw: &Crosswords<VoidListener>) -> Vec<(i32, SemanticPrompt)> {
        (cw.grid.topmost_line().0..=cw.grid.bottommost_line().0)
            .map(|line| (line, cw.grid.header(Line(line)).semantic_prompt()))
            .filter(|(_, mark)| *mark != SemanticPrompt::None)
            .collect()
    }

    const TWO_LINES: &str = "<A>~/some/long/path/x\r\n<Ps>$ <B>";

    #[test]
    fn narrowing_keeps_a_two_line_prompt_one_prompt() {
        // The first line wraps at 10 columns: its tail continues the
        // prompt, so the second line isn't taken for a prompt of its own.
        let mut cw = term(30, 12, 100);
        feed(
            &mut cw,
            &format!("{TWO_LINES}ls\r\n<C>out\r\n<D>{TWO_LINES}"),
        );
        cw.resize(CrosswordsSize::new(10, 12));
        use SemanticPrompt::{Prompt, PromptContinuation as Cont};
        assert_eq!(
            marks(&cw),
            [
                (0, Prompt),
                (1, Cont),
                (2, Cont),
                (4, Prompt),
                (5, Cont),
                (6, Cont)
            ]
        );
        let out = cw.last_command_output().unwrap();
        assert_eq!(out.prompt, Some(Line(0)));
        assert_eq!(cw.command_output_text(&out).as_deref(), Some("out"));
        let at = cw.command_output_at(Line(0)).unwrap();
        assert_eq!(cw.command_output_text(&at).as_deref(), Some("out"));

        // Widening again joins each prompt's rows back as they were.
        cw.resize(CrosswordsSize::new(30, 12));
        assert_eq!(marks(&cw), [(0, Prompt), (1, Cont), (3, Prompt), (4, Cont)]);
        assert_eq!(last_text(&cw).as_deref(), Some("out"));
    }

    #[test]
    fn narrowing_keeps_a_running_command_running() {
        let mut cw = term(30, 12, 100);
        feed(&mut cw, &format!("{TWO_LINES}sleep\r\n<C>tick\r\n"));
        cw.resize(CrosswordsSize::new(10, 12));
        let out = cw.last_command_output().unwrap();
        assert!(out.running);
        assert_eq!(out.prompt, Some(Line(0)));
        assert_eq!(cw.command_output_text(&out).as_deref(), Some("tick"));
    }

    #[test]
    fn narrowing_keeps_a_command_that_printed_nothing() {
        // Narrowed while `true` is typed: it then runs and prints
        // nothing, and its prompt (not its second line) is the one that
        // ran a command.
        let mut cw = term(30, 12, 100);
        feed(
            &mut cw,
            &format!("{TWO_LINES}ls\r\n<C>out\r\n<D>{TWO_LINES}true"),
        );
        cw.resize(CrosswordsSize::new(10, 12));
        feed(&mut cw, &format!("\r\n<C><D>{TWO_LINES}"));
        let out = cw.last_command_output().unwrap();
        assert_eq!(out.output, None);
        assert_eq!(out.prompt, Some(Line(4)));
    }

    #[test]
    fn narrowing_leaves_one_stop_per_prompt_for_prompt_jumps() {
        let mut cw = term(30, 4, 100);
        for i in 0..3 {
            feed(&mut cw, &format!("{TWO_LINES}cmd{i}\r\n<C>out\r\n<D>"));
        }
        feed(&mut cw, TWO_LINES);
        cw.resize(CrosswordsSize::new(10, 4));
        // Up from the bottom: each jump lands on a prompt's first row.
        let mut stops = Vec::new();
        for _ in 0..4 {
            cw.scroll_to_prompt(false);
            let top = -(cw.grid.display_offset() as i32);
            stops.push(cw.grid.header(Line(top)).semantic_prompt());
        }
        assert!(
            stops.iter().all(|&m| m == SemanticPrompt::Prompt),
            "{stops:?}"
        );
    }

    #[test]
    fn a_running_command_stays_running_as_its_prompt_scrolls_away() {
        // The prompt's first row (which `C` flags) goes first, then its
        // second: the command runs on throughout.
        let mut cw = term(20, 4, 3);
        feed(&mut cw, "<A>user@host\r\n<Ps>$ <B>seq\r\n<C>");
        for i in 0..8 {
            let out = cw.last_command_output().unwrap();
            assert!(out.running, "after {i} lines: {out:?}");
            feed(&mut cw, &format!("{i}\r\n"));
        }
        let out = cw.last_command_output().unwrap();
        assert!(out.running && out.truncated && out.prompt.is_none());
        // Once it ends, it isn't.
        feed(&mut cw, "<D>");
        assert!(!cw.last_command_output().unwrap().running);
    }

    #[test]
    fn abandoned_prompts_do_not_hide_the_last_command() {
        let mut cw = term(30, 8, 100);
        feed(
            &mut cw,
            "<A>$ <B>ls\r\n<C>out\r\n<D><A>$ <B>half\r\n<A>$ <B>",
        );
        assert_eq!(last_text(&cw).as_deref(), Some("out"));

        let mut cw = term(30, 8, 100);
        feed(
            &mut cw,
            "<A>$ <B>ls\r\n<C>out\r\n<D><A>$ <B>\x1b[H\x1b[2J<A>$ <B>",
        );
        assert_eq!(last_text(&cw).as_deref(), Some("out"));

        let mut cw = term(30, 8, 100);
        feed(
            &mut cw,
            "<A>$ <B>ls\r\n<C>out\r\n<D><A>$ <B>true\r\n<C><D><A>$ <B>\r\n<A>$ <B>",
        );
        assert_eq!(cw.last_command_output().unwrap().output, None);
    }

    #[test]
    fn prompt_after_unterminated_output_starts_a_fresh_line() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>printf foo\r\n<C>foo<D><A>$ <B>");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(2)));
        assert_eq!(last_text(&cw).as_deref(), Some("foo"));

        let mut cw = term(10, 6, 100);
        feed(&mut cw, "<A>$ <B>echo\r\n<C>0123456789<D><A>$ <B>");
        assert_eq!(
            cw.grid.header(Line(1)).semantic_prompt(),
            SemanticPrompt::None
        );
        assert_eq!(
            cw.grid.header(Line(2)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
        assert_eq!(last_text(&cw).as_deref(), Some("0123456789"));
    }

    #[test]
    fn widening_keeps_a_prompt_that_was_soft_wrapped() {
        let mut cw = term(10, 6, 100);
        feed(
            &mut cw,
            "<A>$ <B>ls\r\n<C>one\r\n<D><A>$ <B>printf foo\r\n<C>foo<D>%         \r \r<A>$ <B>",
        );
        let before = cw.last_command_output().unwrap();
        assert_eq!(cw.command_output_text(&before).unwrap(), "foo%");

        cw.resize(CrosswordsSize::new(30, 6));
        let after = cw.last_command_output().unwrap();
        assert_ne!(after.prompt, Some(Line(0)));
        assert_eq!(cw.command_output_text(&after).unwrap(), "foo%");

        cw.resize(CrosswordsSize::new(10, 6));
        assert_eq!(last_text(&cw).as_deref(), Some("foo%"));
    }

    #[test]
    fn running_needs_output_start_at_this_prompt() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>sleep\r\n<C>\x1bc<A>$ <I>ls\r\nout\r\n");
        assert!(!cw.last_command_output().unwrap().running);

        let mut cw = term(20, 8, 100);
        feed(&mut cw, "<A>$ <B>sleep\r\n<C>\r\n<A>$ <I>ls\r\nout\r\n");
        assert!(!cw.last_command_output().unwrap().running);
    }

    #[test]
    fn copying_a_prompt_line_trims_trailing_spaces() {
        use crate::crosswords::pos::Side;
        use crate::selection::{Selection, SelectionType};

        let mut cw = term(30, 5, 100);
        feed(&mut cw, "<A>$   <B>ls   ");
        cw.selection = Some(Selection::new(
            SelectionType::Lines,
            Pos::new(Line(0), Column(0)),
            Side::Left,
        ));
        assert_eq!(cw.selection_to_string().as_deref(), Some("$   ls\n"));
    }

    #[test]
    fn tags_combine_with_hyperlinks_and_marks() {
        let mut cw = term(30, 5, 100);
        feed(
            &mut cw,
            "<A>\x1b]8;;http://a\x07$ <B>x\x1b]8;;\x07ye\u{301}",
        );
        let row = cw.grid.row(Line(0));
        assert_eq!(row[Column(0)].semantic_content(), SemanticContent::Prompt);
        assert!(row[Column(0)].has_hyperlink());
        assert_eq!(row[Column(2)].semantic_content(), SemanticContent::Input);
        assert!(row[Column(2)].has_hyperlink());
        assert!(!row[Column(2)].has_grapheme());
        assert_eq!(row[Column(3)].semantic_content(), SemanticContent::Input);
        assert!(!row[Column(3)].has_hyperlink());
        assert!(!row[Column(3)].has_grapheme());
        assert_eq!(row[Column(4)].semantic_content(), SemanticContent::Input);
        assert!(row[Column(4)].has_grapheme());
    }

    #[test]
    fn tags_cells_by_content() {
        let mut cw = term(20, 5, 100);
        feed(&mut cw, "<A>$ <B>ls\r\n<C>out");
        let row0 = cw.grid.row(Line(0));
        assert_eq!(row0[Column(0)].semantic_content(), SemanticContent::Prompt);
        assert_eq!(row0[Column(2)].semantic_content(), SemanticContent::Input);
        assert_eq!(row0[Column(5)].semantic_content(), SemanticContent::Output);
        assert_eq!(
            cw.grid[Line(1)][Column(0)].semantic_content(),
            SemanticContent::Output
        );
        assert_eq!(
            cw.grid.header(Line(0)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
        assert_eq!(
            cw.grid.header(Line(1)).semantic_prompt(),
            SemanticPrompt::None
        );
    }

    #[test]
    fn no_shell_integration_has_no_output() {
        let mut cw = term(20, 5, 100);
        feed(&mut cw, "$ ls\r\nout\r\n$ ");
        assert!(!cw.semantic_prompt_seen());
        assert_eq!(cw.last_command_output(), None);
    }

    #[test]
    fn finished_command_at_idle_prompt() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>ls\r\n<C>one\r\n  two\r\n<D><A>$ <B>ec");
        let out = cw.last_command_output().unwrap();
        assert_eq!(out.prompt, Some(Line(0)));
        assert!(!out.running);
        assert!(!out.truncated);
        assert_eq!(
            out.output,
            Some((Pos::new(Line(1), Column(0)), Pos::new(Line(2), Column(4))))
        );
        assert_eq!(cw.command_output_text(&out).unwrap(), "one\n  two");
    }

    #[test]
    fn running_command_reports_output_so_far() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>make\r\n<C>");
        let out = cw.last_command_output().unwrap();
        assert!(out.running);
        assert_eq!(out.output, None);

        feed(&mut cw, "step 1\r\nstep 2");
        let out = cw.last_command_output().unwrap();
        assert!(out.running);
        assert_eq!(cw.command_output_text(&out).unwrap(), "step 1\nstep 2");

        feed(&mut cw, "\r\n<D>");
        assert!(!cw.last_command_output().unwrap().running);
    }

    #[test]
    fn command_without_output_is_distinguished() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>true\r\n<C><D><A>$ <B>");
        let out = cw.last_command_output().unwrap();
        assert_eq!(out.prompt, Some(Line(0)));
        assert_eq!(out.output, None);
        assert_eq!(
            cw.grid.header(Line(1)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
    }

    #[test]
    fn previous_output_is_found_past_an_empty_command() {
        let mut cw = term(20, 8, 100);
        feed(
            &mut cw,
            "<A>$ <B>ls\r\n<C>out\r\n<D><A>$ <B>true\r\n<C><D><A>$ <B>",
        );
        let older = cw.command_output_at(Line(1)).unwrap();
        assert_eq!(older.prompt, Some(Line(0)));
        assert_eq!(cw.command_output_text(&older).unwrap(), "out");
        assert_eq!(cw.last_command_output().unwrap().output, None);
    }

    #[test]
    fn multi_line_prompt_and_wrapped_input_are_excluded() {
        let mut cw = term(10, 8, 100);
        feed(
            &mut cw,
            "<A>user@host\r\n<Ps>$ <B>echo 0123456789\r\n<C>0123456789\r\n<D><A>$ <B>",
        );
        assert_eq!(
            cw.grid.header(Line(1)).semantic_prompt(),
            SemanticPrompt::PromptContinuation
        );
        assert_eq!(
            cw.grid.header(Line(2)).semantic_prompt(),
            SemanticPrompt::PromptContinuation
        );
        let out = cw.last_command_output().unwrap();
        assert_eq!(out.prompt, Some(Line(0)));
        assert_eq!(cw.command_output_text(&out).unwrap(), "0123456789");
    }

    #[test]
    fn input_until_end_of_line() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <I>ls\r\nout\r\n");
        assert_eq!(cw.grid.semantic.content, SemanticContent::Output);
        let out = cw.last_command_output().unwrap();
        assert!(!out.running);
        assert_eq!(cw.command_output_text(&out).unwrap(), "out");
    }

    #[test]
    fn output_on_the_command_row_skips_the_command() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>ls<C> out\r\nmore");
        let out = cw.last_command_output().unwrap();
        assert_eq!(cw.command_output_text(&out).unwrap(), "out\nmore");
    }

    #[test]
    fn text_left_of_a_mid_line_prompt_is_not_output() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "junk<A>$ <B>ls\r\n<C>out\r\n<D><A>$ <B>");
        let out = cw.last_command_output().unwrap();
        assert_eq!(cw.command_output_text(&out).unwrap(), "out");
    }

    #[test]
    fn output_in_scrollback() {
        let mut cw = term(20, 4, 100);
        let lines: Vec<String> = (0..12).map(|i| format!("line {i}")).collect();
        feed(
            &mut cw,
            &format!("<A>$ <B>seq\r\n<C>{}\r\n<D><A>$ <B>", lines.join("\r\n")),
        );
        let out = cw.last_command_output().unwrap();
        assert!(out.prompt.unwrap() < Line(0));
        assert!(!out.truncated);
        assert_eq!(cw.command_output_text(&out).unwrap(), lines.join("\n"));
    }

    #[test]
    fn evicted_prompt_reports_truncated_output() {
        let mut cw = term(20, 4, 5);
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        feed(
            &mut cw,
            &format!("<A>$ <B>seq\r\n<C>{}", lines.join("\r\n")),
        );
        let out = cw.last_command_output().unwrap();
        assert!(out.running);
        assert!(out.truncated);
        assert_eq!(out.prompt, None);
        let text = cw.command_output_text(&out).unwrap();
        assert!(text.ends_with("line 28\nline 29"));
        assert!(!text.contains("seq"));
    }

    #[test]
    fn output_survives_reflow() {
        let mut cw = term(20, 6, 100);
        feed(
            &mut cw,
            "<A>$ <B>cat\r\n<C>abcdefghijklmnop\r\nxyz\r\n<D><A>$ <B>",
        );
        cw.resize(CrosswordsSize::new(6, 6));
        let out = cw.last_command_output().unwrap();
        assert_eq!(
            cw.command_output_text(&out).unwrap(),
            "abcdefghijklmnop\nxyz"
        );
        cw.resize(CrosswordsSize::new(30, 6));
        let out = cw.last_command_output().unwrap();
        assert_eq!(
            cw.command_output_text(&out).unwrap(),
            "abcdefghijklmnop\nxyz"
        );
    }

    #[test]
    fn alternate_screen_is_not_output() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>vim\r\n<C>before\r\n\x1b[?1049h");
        assert_eq!(cw.last_command_output(), None);
        feed(&mut cw, "editor text\r\n<A>fake<B>");
        feed(&mut cw, "\x1b[?1049l<D><A>$ <B>");
        let out = cw.last_command_output().unwrap();
        assert_eq!(cw.command_output_text(&out).unwrap(), "before");
    }

    #[test]
    fn full_reset_forgets_semantic_state() {
        let mut cw = term(20, 6, 100);
        feed(&mut cw, "<A>$ <B>ls\r\n<C>out");
        feed(&mut cw, "\x1bc");
        assert!(!cw.semantic_prompt_seen());
        assert_eq!(cw.last_command_output(), None);
    }
}
