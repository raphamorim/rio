// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use crate::renderer::scrollbar;
use rio_backend::sugarloaf::text::DrawOpts;
use rio_backend::sugarloaf::Sugarloaf;
use rio_backend::tmux::prompt::{PromptKind, TmuxCompletions, TmuxPrompt};
use std::sync::Arc;
use std::time::Instant;

/// Commands kept for the tmux command prompt's history.
const TMUX_HISTORY_LIMIT: usize = 100;

/// Tab going through the candidates for a word of the tmux command prompt.
struct TmuxCompletion {
    /// Where the word starts in the query.
    start: usize,
    matches: Vec<String>,
    index: usize,
}

/// The longest start all of `words` share.
fn common_prefix(words: &[String]) -> &str {
    let Some(first) = words.first() else {
        return "";
    };
    let mut end = first.len();
    for word in &words[1..] {
        end = first
            .char_indices()
            .zip(word.chars())
            .find(|((_, a), b)| a != b)
            .map_or(end.min(word.len()), |((at, _), _)| at.min(end));
    }
    &first[..end]
}

/// Convert `[f32; 4]` colour to `[u8; 4]` for the `Text` API (the
/// vertex shader premultiplies, so pass non-premul RGBA).
#[inline]
fn color_u8(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0].clamp(0.0, 1.0) * 255.0) as u8,
        (c[1].clamp(0.0, 1.0) * 255.0) as u8,
        (c[2].clamp(0.0, 1.0) * 255.0) as u8,
        (c[3].clamp(0.0, 1.0) * 255.0) as u8,
    ]
}

// Layout
const PALETTE_WIDTH: f32 = 480.0;
const PALETTE_CORNER_RADIUS: f32 = 8.0;
const PALETTE_MARGIN_TOP: f32 = 80.0;
const PALETTE_PADDING: f32 = 4.0;

const INPUT_HEIGHT: f32 = 40.0;
const INPUT_FONT_SIZE: f32 = 14.0;
const INPUT_PADDING_X: f32 = 14.0;

const RESULT_ITEM_HEIGHT: f32 = 32.0;
const RESULT_FONT_SIZE: f32 = 13.0;
const SHORTCUT_FONT_SIZE: f32 = 11.0;
const MAX_VISIBLE_RESULTS: usize = 8;

// Copy icon (two overlapping page outlines with rounded corners,
// drawn by layering filled + cutout rounded rects). Sized to fit
// comfortably inside RESULT_ITEM_HEIGHT.
const COPY_ICON_PAGE_W: f32 = 10.0;
const COPY_ICON_PAGE_H: f32 = 12.0;
const COPY_ICON_OFFSET: f32 = 3.0;
const COPY_ICON_STROKE: f32 = 1.0;
const COPY_ICON_RADIUS: f32 = 2.0;
const COPY_ICON_W: f32 = COPY_ICON_PAGE_W + COPY_ICON_OFFSET; // 13
const COPY_ICON_H: f32 = COPY_ICON_PAGE_H + COPY_ICON_OFFSET; // 15

const SEPARATOR_HEIGHT: f32 = 1.0;
const RESULTS_MARGIN_TOP: f32 = 2.0;
const CARET_WIDTH: f32 = 1.5;
const TMUX_LABEL_GAP: f32 = 8.0;
const CARET_BLINK_MS: u128 = 500;

// Colors — dark minimalist
const BACKDROP_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.50];
const BG_COLOR: [f32; 4] = [0.08, 0.08, 0.08, 0.98];
const SELECTED_BG_COLOR: [f32; 4] = [0.15, 0.15, 0.15, 1.0];
const TEXT_COLOR: [f32; 4] = [0.85, 0.85, 0.85, 1.0];
const DIM_TEXT_COLOR: [f32; 4] = [0.35, 0.35, 0.35, 1.0];
const SHORTCUT_TEXT_COLOR: [f32; 4] = [0.30, 0.30, 0.32, 1.0];
const SEPARATOR_COLOR: [f32; 4] = [0.15, 0.15, 0.15, 1.0];
const TMUX_LABEL_COLOR: [f32; 4] = [0.55, 0.55, 0.55, 1.0];

// Depth / order
const DEPTH_BACKDROP: f32 = 0.0;
const DEPTH_BG: f32 = 0.1;
const DEPTH_ELEMENT: f32 = 0.2;
const ORDER: u8 = 20;

/// Actions that can be triggered from the command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    TabCreate,
    TabClose,
    TabCloseUnfocused,
    SelectNextTab,
    SelectPrevTab,
    SplitRight,
    SplitDown,
    SelectNextSplit,
    SelectPrevSplit,
    ConfigEditor,
    WindowCreateNew,
    IncreaseFontSize,
    DecreaseFontSize,
    ResetFontSize,
    ToggleViMode,
    ToggleFullscreen,
    ToggleAppearanceTheme,
    Copy,
    Paste,
    SearchForward,
    SearchBackward,
    ClearHistory,
    CloseCurrentSplitOrTab,
    /// Browse the family names of every registered font. Does NOT
    /// execute a one-shot action — the palette stays open with the
    /// font list as its contents. Handled by `router`, not
    /// `Screen::execute_palette_action`.
    ListFonts,
    Quit,
}

struct Command {
    title: &'static str,
    shortcut: &'static str,
    action: PaletteAction,
}

const COMMANDS: &[Command] = &[
    Command {
        title: "New Tab",
        shortcut: "Cmd+T",
        action: PaletteAction::TabCreate,
    },
    Command {
        title: "Close Tab",
        shortcut: "Cmd+W",
        action: PaletteAction::TabClose,
    },
    Command {
        title: "Close Other Tabs",
        shortcut: "",
        action: PaletteAction::TabCloseUnfocused,
    },
    Command {
        title: "Next Tab",
        shortcut: "Ctrl+Tab",
        action: PaletteAction::SelectNextTab,
    },
    Command {
        title: "Previous Tab",
        shortcut: "Ctrl+Shift+Tab",
        action: PaletteAction::SelectPrevTab,
    },
    Command {
        title: "Split Right",
        shortcut: "Cmd+D",
        action: PaletteAction::SplitRight,
    },
    Command {
        title: "Split Down",
        shortcut: "Cmd+Shift+D",
        action: PaletteAction::SplitDown,
    },
    Command {
        title: "Next Split",
        shortcut: "",
        action: PaletteAction::SelectNextSplit,
    },
    Command {
        title: "Previous Split",
        shortcut: "",
        action: PaletteAction::SelectPrevSplit,
    },
    Command {
        title: "Close Split or Tab",
        shortcut: "",
        action: PaletteAction::CloseCurrentSplitOrTab,
    },
    Command {
        title: "Settings",
        shortcut: "Cmd+,",
        action: PaletteAction::ConfigEditor,
    },
    Command {
        title: "New Window",
        shortcut: "Cmd+N",
        action: PaletteAction::WindowCreateNew,
    },
    Command {
        title: "Increase Font Size",
        shortcut: "Cmd++",
        action: PaletteAction::IncreaseFontSize,
    },
    Command {
        title: "Decrease Font Size",
        shortcut: "Cmd+-",
        action: PaletteAction::DecreaseFontSize,
    },
    Command {
        title: "Reset Font Size",
        shortcut: "Cmd+0",
        action: PaletteAction::ResetFontSize,
    },
    Command {
        title: "Toggle Vi Mode",
        shortcut: "",
        action: PaletteAction::ToggleViMode,
    },
    Command {
        title: "Toggle Fullscreen",
        shortcut: "",
        action: PaletteAction::ToggleFullscreen,
    },
    Command {
        title: "Toggle Appearance Theme",
        shortcut: "",
        action: PaletteAction::ToggleAppearanceTheme,
    },
    Command {
        title: "Copy",
        shortcut: "Cmd+C",
        action: PaletteAction::Copy,
    },
    Command {
        title: "Paste",
        shortcut: "Cmd+V",
        action: PaletteAction::Paste,
    },
    Command {
        title: "Search Forward",
        shortcut: "Cmd+F",
        action: PaletteAction::SearchForward,
    },
    Command {
        title: "Search Backward",
        shortcut: "",
        action: PaletteAction::SearchBackward,
    },
    Command {
        title: "Clear History",
        shortcut: "",
        action: PaletteAction::ClearHistory,
    },
    Command {
        title: "List Fonts",
        shortcut: "",
        action: PaletteAction::ListFonts,
    },
    Command {
        title: "Quit",
        shortcut: "Cmd+Q",
        action: PaletteAction::Quit,
    },
];

/// What the palette is currently browsing and filtering over.
///
/// `Commands` is the default — fuzzy-matches against the static
/// `COMMANDS` list and dispatches a `PaletteAction` on Enter.
///
/// `Fonts` is entered via the `ListFonts` command. The palette stays
/// open, its content is replaced with the owned list of font family
/// names, and Enter closes the palette (no font-switching action yet).
/// The list is owned so the filter pass doesn't keep a borrow on the
/// sugarloaf FontLibrary.
enum PaletteMode {
    Commands,
    Fonts(Vec<String>),
    /// A question from tmux: just an input, in the middle of the window.
    TmuxPrompt(Box<TmuxPrompt>),
}

/// One row in the filtered result list. Variants carry exactly the
/// data the render pass needs — no `&'static Command` vs `&str`
/// lifetime mixing.
enum PaletteRow<'a> {
    Command {
        title: &'a str,
        shortcut: &'a str,
        action: PaletteAction,
    },
    Font {
        family: &'a str,
    },
}

impl<'a> PaletteRow<'a> {
    fn title(&self) -> &'a str {
        match *self {
            PaletteRow::Command { title, .. } => title,
            PaletteRow::Font { family } => family,
        }
    }

    fn shortcut(&self) -> &'a str {
        match *self {
            PaletteRow::Command { shortcut, .. } => shortcut,
            PaletteRow::Font { .. } => "",
        }
    }

    fn action(&self) -> Option<PaletteAction> {
        match *self {
            PaletteRow::Command { action, .. } => Some(action),
            PaletteRow::Font { .. } => None,
        }
    }
}

/// Paint a rounded-rect outline by layering two filled rounded rects:
/// the outer one in `stroke_color`, then a smaller one in `fill_color`
/// inset by `stroke` on all sides to carve out the interior. Sugarloaf
/// has no stroked-rect primitive, so this is how we get a 1px border
/// effect. Nine params is the irreducible minimum here — grouping them
/// into a struct would just shuffle the same fields.
#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    sugarloaf: &mut Sugarloaf,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    stroke: f32,
    radius: f32,
    stroke_color: [f32; 4],
    fill_color: [f32; 4],
    depth: f32,
    order: u8,
) {
    sugarloaf.rounded_rect(
        None,
        x,
        y,
        width,
        height,
        stroke_color,
        depth,
        radius,
        order,
    );
    let inner_radius = (radius - stroke).max(0.0);
    // Inset fill carves out the interior. Painted slightly deeper so
    // it lands on top of the outer rect.
    sugarloaf.rounded_rect(
        None,
        x + stroke,
        y + stroke,
        (width - stroke * 2.0).max(0.0),
        (height - stroke * 2.0).max(0.0),
        fill_color,
        depth + 0.001,
        inner_radius,
        order,
    );
}

/// Paint a "copy" icon (two overlapping rounded page outlines)
/// anchored at `(x, y)`. Drawn from rects only — no font glyph
/// dependency — so it renders consistently regardless of what the
/// user's font stack can produce for ⎘ / 📋 / similar.
///
/// `row_fill_color` is the background behind the icon (palette BG when
/// the row is idle, selection highlight when hovered/selected); it's
/// used to cut out the page interiors so the outlines read as a
/// proper border rather than two solid blobs. Back page painted
/// slightly below the front via depth so the front's cutout
/// correctly hides the overlapping portion of the back's stroke.
#[allow(clippy::too_many_arguments)]
fn draw_copy_icon(
    sugarloaf: &mut Sugarloaf,
    x: f32,
    y: f32,
    stroke_color: [f32; 4],
    row_fill_color: [f32; 4],
    depth: f32,
    order: u8,
) {
    // Back page (upper-left).
    stroke_rounded_rect(
        sugarloaf,
        x,
        y,
        COPY_ICON_PAGE_W,
        COPY_ICON_PAGE_H,
        COPY_ICON_STROKE,
        COPY_ICON_RADIUS,
        stroke_color,
        row_fill_color,
        depth,
        order,
    );
    // Front page (offset down-right), painted above the back so its
    // cutout hides the back's overlapping interior.
    stroke_rounded_rect(
        sugarloaf,
        x + COPY_ICON_OFFSET,
        y + COPY_ICON_OFFSET,
        COPY_ICON_PAGE_W,
        COPY_ICON_PAGE_H,
        COPY_ICON_STROKE,
        COPY_ICON_RADIUS,
        stroke_color,
        row_fill_color,
        depth + 0.01,
        order,
    );
}

/// Fuzzy match: checks if all query chars appear in order in the target.
/// Returns a score (higher = better match), or None if no match.
fn fuzzy_score(query: &str, target: &str) -> Option<i32> {
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let target_lower: Vec<char> = target.to_lowercase().chars().collect();

    if query_lower.is_empty() {
        return Some(0);
    }

    let mut qi = 0;
    let mut score: i32 = 0;
    let mut prev_match = false;
    let mut first_match_pos = None;

    for (ti, &tc) in target_lower.iter().enumerate() {
        if qi < query_lower.len() && tc == query_lower[qi] {
            if first_match_pos.is_none() {
                first_match_pos = Some(ti);
            }
            // Consecutive match bonus
            if prev_match {
                score += 5;
            }
            // Word boundary bonus (start of string or after space/punctuation)
            if ti == 0 || !target_lower[ti - 1].is_alphanumeric() {
                score += 10;
            }
            prev_match = true;
            qi += 1;
        } else {
            prev_match = false;
        }
    }

    if qi < query_lower.len() {
        return None; // Not all query chars matched
    }

    // Bonus for matching near the start
    if let Some(pos) = first_match_pos {
        score += (20_i32).saturating_sub(pos as i32);
    }

    Some(score)
}

/// Command palette UI component (Raycast-style)
pub struct CommandPalette {
    enabled: bool,
    pub query: String,
    pub selected_index: usize,
    scroll_offset: usize,
    pub has_adaptive_theme: bool,
    /// Which list the palette is showing (commands or fonts).
    mode: PaletteMode,
    /// Timestamp for caret blinking
    caret_blink_start: Instant,
    /// Timestamp of the last event that actually changed `scroll_offset`.
    /// Drives the scrollbar fade-in/fade-out, sharing the terminal
    /// scrollbar's 2 s delay + 300 ms fade envelope via
    /// `scrollbar::opacity_from_last_scroll`. `None` while the palette
    /// has never scrolled since it opened — scrollbar stays hidden.
    last_scroll_time: Option<Instant>,
    /// Logical window height as of the last render, to centre a prompt.
    window_height: f32,
    /// Id of the latest prompt, to match up the formats tmux expands for it.
    tmux_prompt_id: u64,
    tmux_completions: Arc<TmuxCompletions>,
    tmux_completion: Option<TmuxCompletion>,
    /// Commands run at the tmux command prompt, oldest first.
    tmux_history: Vec<String>,
    /// The command of the history being shown, if one is.
    tmux_history_index: Option<usize>,
    /// What was typed before going through the history.
    tmux_history_draft: String,
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self {
            enabled: false,
            query: String::new(),
            selected_index: 0,
            scroll_offset: 0,
            has_adaptive_theme: false,
            mode: PaletteMode::Commands,
            caret_blink_start: Instant::now(),
            last_scroll_time: None,
            window_height: 0.0,
            tmux_prompt_id: 0,
            tmux_completions: Arc::default(),
            tmux_completion: None,
            tmux_history: Vec::new(),
            tmux_history_index: None,
            tmux_history_draft: String::new(),
        }
    }
}

impl CommandPalette {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.query.clear();
            self.selected_index = 0;
            self.scroll_offset = 0;
            self.caret_blink_start = Instant::now();
            // Clear scrollbar history so reopening the palette never
            // flashes a leftover scrollbar from the previous session.
            self.last_scroll_time = None;
            // Always re-open into Commands mode — a stale Fonts list
            // from a previous session would be misleading (fonts may
            // have changed) and surprising (user toggles palette and
            // finds themselves on the font list).
            self.mode = PaletteMode::Commands;
        }
    }

    /// Swap the palette into font-browsing mode with the given family
    /// list. Clears the query so the full list is visible, keeps the
    /// palette open. Called by the router after the user picks the
    /// `List Fonts` command.
    pub fn enter_fonts_mode(&mut self, fonts: Vec<String>) {
        self.mode = PaletteMode::Fonts(fonts);
        self.query.clear();
        self.selected_index = 0;
        self.scroll_offset = 0;
        self.caret_blink_start = Instant::now();
        self.last_scroll_time = None;
    }

    /// Ask a question from tmux. Returns what tmux needs to expand for it,
    /// under the id to hand to [`Self::set_tmux_formats`].
    pub fn open_tmux_prompt(
        &mut self,
        prompt: TmuxPrompt,
        completions: Arc<TmuxCompletions>,
    ) -> Option<(u64, Vec<String>)> {
        self.set_enabled(true);
        self.tmux_completions = completions;
        self.tmux_completion = None;
        self.tmux_history_index = None;
        self.tmux_prompt_id += 1;
        let formats = prompt.formats();
        self.query = prompt.input().to_owned();
        self.mode = PaletteMode::TmuxPrompt(Box::new(prompt));
        (!formats.is_empty()).then_some((self.tmux_prompt_id, formats))
    }

    /// The question being asked, if there is one.
    pub fn tmux_prompt(&self) -> Option<&TmuxPrompt> {
        match &self.mode {
            PaletteMode::TmuxPrompt(prompt) if self.enabled => Some(prompt),
            _ => None,
        }
    }

    /// Take the formats tmux expanded, unless the prompt has moved on. Text
    /// the user typed in the meantime stays.
    pub fn set_tmux_formats(&mut self, id: u64, formats: &[String]) {
        if id != self.tmux_prompt_id || !self.enabled {
            return;
        }
        if let PaletteMode::TmuxPrompt(prompt) = &mut self.mode {
            let unexpanded = prompt.input() == self.query;
            prompt.set_formats(formats);
            if unexpanded {
                self.query = prompt.input().to_owned();
            }
        }
    }

    /// Answer the current question with what was typed. Moves on to the next
    /// question, or closes and returns the commands to run.
    pub fn answer_tmux_prompt(&mut self) -> Option<String> {
        let PaletteMode::TmuxPrompt(prompt) = &mut self.mode else {
            return None;
        };
        let line = self.query.trim();
        if prompt.takes_commands() && !line.is_empty() {
            if self.tmux_history.last().map(String::as_str) != Some(line) {
                self.tmux_history.push(line.to_owned());
            }
            if self.tmux_history.len() > TMUX_HISTORY_LIMIT {
                self.tmux_history.remove(0);
            }
        }
        self.tmux_history_index = None;
        self.tmux_completion = None;
        let commands = prompt.answer(&self.query);
        self.query = prompt.input().to_owned();
        self.caret_blink_start = Instant::now();
        if commands.is_some() {
            self.set_enabled(false);
        }
        commands
    }

    /// Append committed or typed text to the query, applying the
    /// shared overlay input policy (`is_printable_text`) so the key
    /// path and the IME commit path can never drift. Returns whether
    /// anything was appended.
    pub fn append_query(&mut self, text: &str) -> bool {
        if !crate::renderer::is_printable_text(text) {
            return false;
        }
        // A confirmation takes a key, not text.
        if self
            .tmux_prompt()
            .is_some_and(|prompt| prompt.kind() != PromptKind::Text)
        {
            return false;
        }
        let query = format!("{}{}", self.query, text);
        self.set_query(query);
        true
    }

    /// Whether the tmux prompt being asked takes commands.
    fn tmux_takes_commands(&self) -> bool {
        self.tmux_prompt().is_some_and(TmuxPrompt::takes_commands)
    }

    /// Complete the last word at the tmux command prompt: all of it if
    /// only one thing fits, else as far as the candidates agree, and from
    /// there through the candidates themselves. `forward` is Tab rather
    /// than Shift-Tab.
    pub fn complete_tmux_prompt(&mut self, forward: bool) {
        if !self.tmux_takes_commands() {
            return;
        }
        self.caret_blink_start = Instant::now();
        if let Some(completion) = &mut self.tmux_completion {
            let count = completion.matches.len();
            completion.index = if forward {
                (completion.index + 1) % count
            } else {
                (completion.index + count - 1) % count
            };
            self.query.truncate(completion.start);
            self.query.push_str(&completion.matches[completion.index]);
            return;
        }

        let (start, matches) = self.tmux_completions.complete(&self.query);
        let matches: Vec<String> = matches.into_iter().map(str::to_owned).collect();
        let typed = self.query.len() - start;
        match matches.as_slice() {
            [] => {}
            [only] => {
                self.query.truncate(start);
                self.query.push_str(only);
                self.query.push(' ');
            }
            _ => {
                let common = common_prefix(&matches);
                self.query.truncate(start);
                if common.len() > typed {
                    self.query.push_str(common);
                    return;
                }
                let index = if forward { 0 } else { matches.len() - 1 };
                self.query.push_str(&matches[index]);
                self.tmux_completion = Some(TmuxCompletion {
                    start,
                    matches,
                    index,
                });
            }
        }
    }

    /// Go back (`older`) or forward through the commands run at the tmux
    /// command prompt. Past the newest is what was being typed.
    pub fn tmux_history(&mut self, older: bool) {
        if !self.tmux_takes_commands() || self.tmux_history.is_empty() {
            return;
        }
        let newest = self.tmux_history.len() - 1;
        let index = match (self.tmux_history_index, older) {
            (None, false) => return,
            (None, true) => {
                self.tmux_history_draft = self.query.clone();
                Some(newest)
            }
            (Some(index), true) => Some(index.saturating_sub(1)),
            (Some(index), false) if index < newest => Some(index + 1),
            (Some(_), false) => None,
        };
        self.tmux_history_index = index;
        self.query = match index {
            Some(index) => self.tmux_history[index].clone(),
            None => self.tmux_history_draft.clone(),
        };
        self.tmux_completion = None;
        self.caret_blink_start = Instant::now();
    }

    /// The candidates to list under the tmux command prompt, and which of
    /// them Tab has put in.
    fn tmux_candidates(&self) -> (Vec<String>, Option<usize>) {
        if !self.tmux_takes_commands() {
            return (Vec::new(), None);
        }
        if let Some(completion) = &self.tmux_completion {
            return (completion.matches.clone(), Some(completion.index));
        }
        let (start, matches) = self.tmux_completions.complete(&self.query);
        if start == self.query.len() {
            return (Vec::new(), None);
        }
        (matches.into_iter().map(str::to_owned).collect(), None)
    }

    pub fn set_query(&mut self, query: String) {
        self.tmux_completion = None;
        self.tmux_history_index = None;
        self.query = query;
        self.selected_index = 0;
        self.scroll_offset = 0;
        self.caret_blink_start = Instant::now();
        // Typing reshapes the list entirely — drop any scrollbar
        // fade state so the next scroll starts with a clean timer.
        self.last_scroll_time = None;
    }

    pub fn move_selection_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
            if self.selected_index < self.scroll_offset {
                self.scroll_offset = self.selected_index;
                self.last_scroll_time = Some(Instant::now());
            }
        }
    }

    pub fn move_selection_down(&mut self) {
        let count = self.filtered_rows().len();
        if self.selected_index < count.saturating_sub(1) {
            self.selected_index += 1;
            if self.selected_index >= self.scroll_offset + MAX_VISIBLE_RESULTS {
                self.scroll_offset = self.selected_index - MAX_VISIBLE_RESULTS + 1;
                self.last_scroll_time = Some(Instant::now());
            }
        }
    }

    pub fn get_selected_action(&self) -> Option<PaletteAction> {
        self.filtered_rows()
            .get(self.selected_index)
            .and_then(|(_, row)| row.action())
    }

    /// Selected family name if (and only if) the palette is in fonts
    /// mode and the selection points at a valid row. Owned `String`
    /// so the caller can mutate the palette state (`set_enabled`) in
    /// the same statement without fighting the borrow checker.
    pub fn get_selected_font(&self) -> Option<String> {
        self.filtered_rows()
            .get(self.selected_index)
            .and_then(|(_, row)| match row {
                PaletteRow::Font { family } => Some((*family).to_owned()),
                PaletteRow::Command { .. } => None,
            })
    }

    /// Filtered list of rows for the current mode. Both modes share
    /// the same fuzzy-score + sort pipeline so typing behaves
    /// identically in either view.
    fn filtered_rows(&self) -> Vec<(i32, PaletteRow<'_>)> {
        let mut results: Vec<(i32, PaletteRow<'_>)> = match &self.mode {
            PaletteMode::Commands => {
                let has_adaptive = self.has_adaptive_theme;
                COMMANDS
                    .iter()
                    .filter(|cmd| {
                        if cmd.action == PaletteAction::ToggleAppearanceTheme {
                            return has_adaptive;
                        }
                        true
                    })
                    .filter_map(|cmd| {
                        let score = fuzzy_score(&self.query, cmd.title)?;
                        Some((
                            score,
                            PaletteRow::Command {
                                title: cmd.title,
                                shortcut: cmd.shortcut,
                                action: cmd.action,
                            },
                        ))
                    })
                    .collect()
            }
            PaletteMode::Fonts(fonts) => fonts
                .iter()
                .filter_map(|family| {
                    let score = fuzzy_score(&self.query, family)?;
                    Some((score, PaletteRow::Font { family }))
                })
                .collect(),
            PaletteMode::TmuxPrompt(_) => Vec::new(),
        };

        results.sort_by_key(|r| std::cmp::Reverse(r.0));
        results
    }

    /// Returns the palette geometry (x, y, width, height) for hit-testing.
    fn palette_rect(&self, window_width: f32, scale_factor: f32) -> (f32, f32, f32, f32) {
        let px = (window_width / scale_factor - PALETTE_WIDTH) / 2.0;
        if matches!(self.mode, PaletteMode::TmuxPrompt(_)) {
            let h = PALETTE_PADDING * 2.0 + INPUT_HEIGHT;
            // Centred on the input alone, so candidates don't move it.
            let py = ((self.window_height - h) / 2.0).max(0.0);
            let rows = self.tmux_candidates().0.len().min(MAX_VISIBLE_RESULTS);
            let list = if rows == 0 {
                0.0
            } else {
                SEPARATOR_HEIGHT + RESULTS_MARGIN_TOP + RESULT_ITEM_HEIGHT * rows as f32
            };
            return (px, py, PALETTE_WIDTH, h + list);
        }
        let py = PALETTE_MARGIN_TOP;
        let h = PALETTE_PADDING
            + INPUT_HEIGHT
            + SEPARATOR_HEIGHT
            + RESULTS_MARGIN_TOP
            + RESULT_ITEM_HEIGHT * MAX_VISIBLE_RESULTS as f32
            + PALETTE_PADDING;
        (px, py, PALETTE_WIDTH, h)
    }

    /// Hit-test a mouse click. Returns Some(index) if a result row was clicked,
    /// or None if clicked outside the palette or on the input area.
    /// Returns Err(()) if clicked outside the palette entirely (should close).
    pub fn hit_test(
        &self,
        mouse_x: f32,
        mouse_y: f32,
        window_width: f32,
        scale_factor: f32,
    ) -> Result<Option<usize>, ()> {
        let (px, py, pw, ph) = self.palette_rect(window_width, scale_factor);

        // Outside palette bounds
        if mouse_x < px || mouse_x > px + pw || mouse_y < py || mouse_y > py + ph {
            return Err(()); // Close palette
        }

        // Results area starts after input + separator
        let results_y =
            py + PALETTE_PADDING + INPUT_HEIGHT + SEPARATOR_HEIGHT + RESULTS_MARGIN_TOP;
        if mouse_y < results_y {
            return Ok(None); // Clicked on input area
        }

        let relative_y = mouse_y - results_y;
        let row = (relative_y / RESULT_ITEM_HEIGHT) as usize;
        let filtered_count = self.filtered_rows().len();
        let actual_index = self.scroll_offset + row;

        if actual_index < filtered_count {
            Ok(Some(actual_index))
        } else {
            Ok(None)
        }
    }

    /// Update selection based on mouse position. Returns true if selection changed.
    pub fn hover(
        &mut self,
        mouse_x: f32,
        mouse_y: f32,
        window_width: f32,
        scale_factor: f32,
    ) -> bool {
        if let Ok(Some(index)) =
            self.hit_test(mouse_x, mouse_y, window_width, scale_factor)
        {
            if self.selected_index != index {
                self.selected_index = index;
                return true;
            }
        }
        false
    }

    /// The question and its answer on one line. An answer too long for the
    /// line shows its end, which is where the typing happens.
    fn render_tmux_prompt(
        &self,
        sugarloaf: &mut Sugarloaf,
        prompt: &TmuxPrompt,
        input_x: f32,
        input_y: f32,
        input_width: f32,
    ) {
        let text_y = input_y + (INPUT_HEIGHT - INPUT_FONT_SIZE) / 2.0;
        let label_opts = DrawOpts {
            font_size: INPUT_FONT_SIZE,
            color: color_u8(TMUX_LABEL_COLOR),
            ..DrawOpts::default()
        };
        let text_opts = DrawOpts {
            font_size: INPUT_FONT_SIZE,
            color: color_u8(TEXT_COLOR),
            ..DrawOpts::default()
        };

        let label_x = input_x + INPUT_PADDING_X;
        let ui = sugarloaf.text_mut();
        let label_width = ui.draw(label_x, text_y, prompt.label(), &label_opts);
        if prompt.kind() != PromptKind::Text {
            return;
        }

        let text_x = label_x + label_width + TMUX_LABEL_GAP;
        let room = input_x + input_width - INPUT_PADDING_X - text_x;
        let mut text = self.query.as_str();
        while !text.is_empty() && ui.measure(text, &text_opts) > room {
            let mut chars = text.chars();
            chars.next();
            text = chars.as_str();
        }
        let text_width = if text.is_empty() {
            0.0
        } else {
            ui.draw(text_x, text_y, text, &text_opts)
        };

        let elapsed_ms = self.caret_blink_start.elapsed().as_millis();
        if (elapsed_ms / CARET_BLINK_MS).is_multiple_of(2) {
            let caret_height = INPUT_FONT_SIZE + 4.0;
            sugarloaf.rect(
                None,
                text_x + text_width,
                input_y + (INPUT_HEIGHT - caret_height) / 2.0 + 2.0,
                CARET_WIDTH,
                caret_height,
                TEXT_COLOR,
                DEPTH_ELEMENT,
                ORDER,
            );
        }
    }

    /// What the word being typed at the tmux command prompt could be.
    fn render_tmux_candidates(
        &self,
        sugarloaf: &mut Sugarloaf,
        input_x: f32,
        input_y: f32,
        input_width: f32,
    ) {
        let (candidates, selected) = self.tmux_candidates();
        if candidates.is_empty() {
            return;
        }
        let sep_y = input_y + INPUT_HEIGHT;
        sugarloaf.rect(
            None,
            input_x,
            sep_y,
            input_width,
            SEPARATOR_HEIGHT,
            SEPARATOR_COLOR,
            DEPTH_ELEMENT,
            ORDER,
        );

        let first =
            selected.map_or(0, |index| (index + 1).saturating_sub(MAX_VISIBLE_RESULTS));
        let results_y = sep_y + SEPARATOR_HEIGHT + RESULTS_MARGIN_TOP;
        for (row, (index, candidate)) in candidates
            .iter()
            .enumerate()
            .skip(first)
            .take(MAX_VISIBLE_RESULTS)
            .enumerate()
        {
            let item_y = results_y + RESULT_ITEM_HEIGHT * row as f32;
            let is_selected = selected == Some(index);
            if is_selected {
                sugarloaf.rounded_rect(
                    None,
                    input_x,
                    item_y,
                    input_width,
                    RESULT_ITEM_HEIGHT,
                    SELECTED_BG_COLOR,
                    DEPTH_ELEMENT,
                    4.0,
                    ORDER,
                );
            }
            let opts = DrawOpts {
                font_size: RESULT_FONT_SIZE,
                color: color_u8(if is_selected {
                    TEXT_COLOR
                } else {
                    [0.55, 0.55, 0.55, 1.0]
                }),
                ..DrawOpts::default()
            };
            let text_y = item_y + (RESULT_ITEM_HEIGHT - RESULT_FONT_SIZE) / 2.0;
            sugarloaf.text_mut().draw(
                input_x + INPUT_PADDING_X,
                text_y,
                candidate,
                &opts,
            );
        }
    }

    pub fn render(&mut self, sugarloaf: &mut Sugarloaf, dimensions: (f32, f32, f32)) {
        if !self.enabled {
            // Immediate mode: not drawing == not visible.
            return;
        }

        let (window_width, window_height, scale_factor) = dimensions;
        self.window_height = window_height / scale_factor;

        let (palette_x, palette_y, palette_width, palette_height) =
            self.palette_rect(window_width, scale_factor);

        sugarloaf.rect(
            None,
            0.0,
            0.0,
            window_width / scale_factor,
            window_height / scale_factor,
            BACKDROP_COLOR,
            DEPTH_BACKDROP,
            ORDER,
        );

        sugarloaf.rounded_rect(
            None,
            palette_x,
            palette_y,
            palette_width,
            palette_height,
            BG_COLOR,
            DEPTH_BG,
            PALETTE_CORNER_RADIUS,
            ORDER,
        );

        let input_x = palette_x + PALETTE_PADDING;
        let input_y = palette_y + PALETTE_PADDING;
        let input_width = palette_width - PALETTE_PADDING * 2.0;

        // No separate input background — blends with palette bg for minimalism

        if let PaletteMode::TmuxPrompt(prompt) = &self.mode {
            self.render_tmux_prompt(sugarloaf, prompt, input_x, input_y, input_width);
            self.render_tmux_candidates(sugarloaf, input_x, input_y, input_width);
            return;
        }

        let placeholder = match self.mode {
            PaletteMode::Commands => "Type a command...",
            PaletteMode::Fonts(_) => "Type a font name...",
            PaletteMode::TmuxPrompt(_) => "",
        };
        let display_text = if self.query.is_empty() {
            placeholder
        } else {
            self.query.as_str()
        };
        let text_color = if self.query.is_empty() {
            DIM_TEXT_COLOR
        } else {
            TEXT_COLOR
        };

        let text_x = input_x + INPUT_PADDING_X;
        let text_y = input_y + (INPUT_HEIGHT - INPUT_FONT_SIZE) / 2.0;
        let input_opts = DrawOpts {
            font_size: INPUT_FONT_SIZE,
            color: color_u8(text_color),
            ..DrawOpts::default()
        };
        let input_rendered_width =
            sugarloaf
                .text_mut()
                .draw(text_x, text_y, display_text, &input_opts);

        let elapsed_ms = self.caret_blink_start.elapsed().as_millis();
        let caret_visible = (elapsed_ms / CARET_BLINK_MS).is_multiple_of(2);

        if caret_visible {
            let text_width = if self.query.is_empty() {
                0.0
            } else {
                input_rendered_width
            };

            let caret_x = text_x + text_width;
            let caret_height = INPUT_FONT_SIZE + 4.0;
            let caret_y = input_y + (INPUT_HEIGHT - caret_height) / 2.0 + 2.0;

            sugarloaf.rect(
                None,
                caret_x,
                caret_y,
                CARET_WIDTH,
                caret_height,
                TEXT_COLOR,
                DEPTH_ELEMENT,
                ORDER,
            );
        }

        let sep_y = input_y + INPUT_HEIGHT;
        sugarloaf.rect(
            None,
            palette_x + PALETTE_PADDING,
            sep_y,
            palette_width - PALETTE_PADDING * 2.0,
            SEPARATOR_HEIGHT,
            SEPARATOR_COLOR,
            DEPTH_ELEMENT,
            ORDER,
        );

        let results_y = sep_y + SEPARATOR_HEIGHT + RESULTS_MARGIN_TOP;
        let filtered = self.filtered_rows();

        let shortcut_opts = DrawOpts {
            font_size: SHORTCUT_FONT_SIZE,
            color: color_u8(SHORTCUT_TEXT_COLOR),
            ..DrawOpts::default()
        };

        for (display_i, (_, row)) in filtered
            .iter()
            .skip(self.scroll_offset)
            .take(MAX_VISIBLE_RESULTS)
            .enumerate()
        {
            let actual_index = self.scroll_offset + display_i;
            let item_y = results_y + RESULT_ITEM_HEIGHT * display_i as f32;
            let is_selected = actual_index == self.selected_index;

            // Selection highlight
            if is_selected {
                sugarloaf.rounded_rect(
                    None,
                    input_x,
                    item_y,
                    input_width,
                    RESULT_ITEM_HEIGHT,
                    SELECTED_BG_COLOR,
                    DEPTH_ELEMENT,
                    4.0,
                    ORDER,
                );
            }

            let result_opts = DrawOpts {
                font_size: RESULT_FONT_SIZE,
                color: color_u8(if is_selected {
                    TEXT_COLOR
                } else {
                    [0.55, 0.55, 0.55, 1.0]
                }),
                ..DrawOpts::default()
            };
            let row_text_x = input_x + INPUT_PADDING_X;
            let row_text_y = item_y + (RESULT_ITEM_HEIGHT - RESULT_FONT_SIZE) / 2.0;
            sugarloaf
                .text_mut()
                .draw(row_text_x, row_text_y, row.title(), &result_opts);

            // Right-side hint: shortcut for commands, copy icon for
            // font rows (signals "Enter copies this to clipboard").
            let shortcut = row.shortcut();
            let is_font_row = matches!(row, PaletteRow::Font { .. });
            if !shortcut.is_empty() {
                let ui = sugarloaf.text_mut();
                let shortcut_width = ui.measure(shortcut, &shortcut_opts);
                let shortcut_x = input_x + input_width - INPUT_PADDING_X - shortcut_width;
                let shortcut_y = item_y + (RESULT_ITEM_HEIGHT - SHORTCUT_FONT_SIZE) / 2.0;
                ui.draw(shortcut_x, shortcut_y, shortcut, &shortcut_opts);
            }

            if is_font_row {
                let stroke_color = if is_selected {
                    TEXT_COLOR
                } else {
                    SHORTCUT_TEXT_COLOR
                };
                // Cutout inside each page uses the row's own background
                // so the border reads as a clean outline on either
                // palette-bg (idle) or selection-highlight-bg (hovered).
                let row_fill_color = if is_selected {
                    SELECTED_BG_COLOR
                } else {
                    BG_COLOR
                };
                let icon_x = input_x + input_width - INPUT_PADDING_X - COPY_ICON_W;
                let icon_y = item_y + (RESULT_ITEM_HEIGHT - COPY_ICON_H) / 2.0;
                draw_copy_icon(
                    sugarloaf,
                    icon_x,
                    icon_y,
                    stroke_color,
                    row_fill_color,
                    DEPTH_ELEMENT,
                    ORDER,
                );
            }
        }

        // Scrollbar: shares the terminal scrollbar's visual language
        // (6 px wide, gray semi-transparent, 2 s visibility + 300 ms
        // fade after the last scroll event) via `renderer::scrollbar`.
        // Drawn only when the palette has actually been scrolled —
        // hidden on first open, faded out 2.3 s after the last scroll.
        let total = filtered.len();
        let track_height = MAX_VISIBLE_RESULTS as f32 * RESULT_ITEM_HEIGHT;
        let normalized = if total > MAX_VISIBLE_RESULTS {
            self.scroll_offset as f32 / (total - MAX_VISIBLE_RESULTS) as f32
        } else {
            0.0
        };
        if let Some((thumb_y, thumb_height)) = scrollbar::compute_thumb(
            MAX_VISIBLE_RESULTS,
            total,
            results_y,
            track_height,
            normalized,
        ) {
            let opacity = scrollbar::opacity_from_last_scroll(
                self.last_scroll_time,
                false, // palette has no drag interaction
            );
            let bar_x = input_x + input_width
                - scrollbar::SCROLLBAR_WIDTH
                - scrollbar::SCROLLBAR_MARGIN;
            // Palette backdrop + bg rects use ORDER=20; the terminal
            // scrollbar's default ORDER=5 would land *under* them and
            // be invisible. Piggy-back on the palette's own order, at
            // a depth slightly above the selection highlight so a
            // hovered row doesn't mask the thumb.
            scrollbar::draw_thumb(
                sugarloaf,
                bar_x,
                thumb_y,
                thumb_height,
                opacity,
                false,
                DEPTH_ELEMENT + 0.05,
                ORDER,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl CommandPalette {
        fn open_plain(&mut self, prompt: TmuxPrompt) -> Option<(u64, Vec<String>)> {
            let mut completions = TmuxCompletions::default();
            completions.set_commands([
                "select-pane selectp",
                "select-window selectw",
                "set-option set",
                "new-window neww",
            ]);
            completions.add_options(["status on", "status-style x", "window-style x"]);
            self.open_tmux_prompt(prompt, Arc::new(completions))
        }

        fn type_text(&mut self, text: &str) {
            self.append_query(text);
        }
    }

    #[test]
    fn tab_completes_as_far_as_the_candidates_agree() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.type_text("sel");
        assert_eq!(palette.tmux_candidates().0.len(), 4);
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "select");
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "select-pane");
        assert_eq!(palette.tmux_candidates().1, Some(0));
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "select-window");
        palette.complete_tmux_prompt(false);
        assert_eq!(palette.query, "select-pane");

        // Typing ends the cycle, and a single candidate is taken whole.
        palette.type_text(" ; new-w");
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "select-pane ; new-window ");
    }

    #[test]
    fn tab_completes_options_after_set() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.type_text("set -g win");
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "set -g window-style ");
        palette.type_text("bg=red");
        palette.complete_tmux_prompt(true);
        assert_eq!(palette.query, "set -g window-style bg=red");
        assert!(palette.tmux_candidates().0.is_empty());
    }

    #[test]
    fn nothing_is_listed_until_a_word_is_started() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        assert!(palette.tmux_candidates().0.is_empty());
        palette.type_text("s");
        assert!(!palette.tmux_candidates().0.is_empty());
    }

    #[test]
    fn other_prompts_have_no_completion_or_history() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.type_text("neww");
        palette.answer_tmux_prompt();
        palette.open_plain(tmux_prompt(
            r##"command-prompt -I "#W" "rename-window '%%'""##,
        ));
        palette.set_query(String::from("se"));
        palette.complete_tmux_prompt(true);
        palette.tmux_history(true);
        assert_eq!(palette.query, "se");
        assert!(palette.tmux_candidates().0.is_empty());
    }

    #[test]
    fn history_goes_back_and_returns_to_what_was_typed() {
        let mut palette = CommandPalette::new();
        for command in ["neww", "selectp -U", "selectp -U", ""] {
            palette.open_plain(tmux_prompt("command-prompt"));
            palette.type_text(command);
            palette.answer_tmux_prompt();
        }
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.type_text("dra");
        palette.tmux_history(true);
        assert_eq!(palette.query, "selectp -U");
        palette.tmux_history(true);
        assert_eq!(palette.query, "neww");
        palette.tmux_history(true);
        assert_eq!(palette.query, "neww");
        palette.tmux_history(false);
        palette.tmux_history(false);
        assert_eq!(palette.query, "dra");
        palette.tmux_history(false);
        assert_eq!(palette.query, "dra");
    }

    #[test]
    fn common_prefixes() {
        let words =
            |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            common_prefix(&words(&["select-pane", "select-window"])),
            "select-"
        );
        assert_eq!(common_prefix(&words(&["ab", "a"])), "a");
        assert_eq!(common_prefix(&words(&["é1", "é2"])), "é");
        assert_eq!(common_prefix(&[]), "");
    }

    fn tmux_prompt(command: &str) -> TmuxPrompt {
        TmuxPrompt::parse(command).unwrap()
    }

    #[test]
    fn a_tmux_prompt_starts_with_its_input_and_has_no_rows() {
        let mut palette = CommandPalette::new();
        let asked = palette.open_plain(tmux_prompt(
            r#"command-prompt -I "main" "rename-window '%%'""#,
        ));
        assert_eq!(asked, None);
        assert_eq!(palette.query, "main");
        assert!(palette.filtered_rows().is_empty());
        assert!(palette.get_selected_action().is_none());
    }

    #[test]
    fn a_tmux_prompt_answers_with_its_commands_and_closes() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.append_query("neww");
        assert_eq!(palette.answer_tmux_prompt().as_deref(), Some("neww"));
        assert!(!palette.is_enabled());
        assert!(palette.tmux_prompt().is_none());
    }

    #[test]
    fn a_tmux_prompt_stays_open_between_questions() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt(
            r#"command-prompt -p "a,b" -I "1,2" "run %1 %2""#,
        ));
        assert_eq!(palette.answer_tmux_prompt(), None);
        assert!(palette.is_enabled());
        assert_eq!(palette.query, "2");
        assert_eq!(palette.answer_tmux_prompt().as_deref(), Some("run 1 2"));
    }

    #[test]
    fn expanded_formats_fill_an_untouched_input() {
        let mut palette = CommandPalette::new();
        let (id, formats) = palette
            .open_plain(tmux_prompt(r##"command-prompt -I "#W" "run '%%'""##))
            .unwrap();
        assert_eq!(formats, ["(run)", "#W"]);
        palette.set_tmux_formats(id, &["(run)".into(), "logs".into()]);
        assert_eq!(palette.query, "logs");
    }

    #[test]
    fn expanded_formats_leave_typed_text_alone() {
        let mut palette = CommandPalette::new();
        let (id, _) = palette
            .open_plain(tmux_prompt(r##"command-prompt -I "#W" "run '%%'""##))
            .unwrap();
        palette.append_query("x");
        palette.set_tmux_formats(id, &["(run)".into(), "logs".into()]);
        assert_eq!(palette.query, "#Wx");
    }

    #[test]
    fn expanded_formats_for_an_old_prompt_are_dropped() {
        let mut palette = CommandPalette::new();
        let (id, _) = palette
            .open_plain(tmux_prompt(r##"command-prompt -I "#W" "run '%%'""##))
            .unwrap();
        palette.open_plain(tmux_prompt(r##"command-prompt -I "#S" "go '%%'""##));
        palette.set_tmux_formats(id, &["(run)".into(), "logs".into()]);
        assert_eq!(palette.query, "#S");
    }

    #[test]
    fn confirmations_take_no_text() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("confirm-before kill-pane"));
        assert!(!palette.append_query("y"));
        assert_eq!(palette.query, "");
    }

    #[test]
    fn a_tmux_prompt_sits_in_the_middle_of_the_window() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.window_height = 600.0;
        let (_, y, _, height) = palette.palette_rect(1000.0, 1.0);
        assert_eq!(y + height / 2.0, 300.0);
    }

    #[test]
    fn the_command_list_goes_back_to_normal_after_a_tmux_prompt() {
        let mut palette = CommandPalette::new();
        palette.open_plain(tmux_prompt("command-prompt"));
        palette.set_enabled(false);
        palette.set_enabled(true);
        assert!(palette.tmux_prompt().is_none());
        assert!(!palette.filtered_rows().is_empty());
    }

    #[test]
    fn test_set_enabled_resets_state() {
        let mut palette = CommandPalette::new();
        palette.set_query("test".to_string());
        palette.selected_index = 3;
        palette.scroll_offset = 2;

        palette.set_enabled(true);

        assert!(palette.query.is_empty());
        assert_eq!(palette.selected_index, 0);
        assert_eq!(palette.scroll_offset, 0);
    }

    #[test]
    fn test_filtered_commands_empty_query() {
        let palette = CommandPalette::new();
        let filtered = palette.filtered_rows();
        // ToggleAppearanceTheme is hidden when has_adaptive_theme is false
        assert_eq!(filtered.len(), COMMANDS.len() - 1);
    }

    #[test]
    fn test_filtered_commands_by_title() {
        let mut palette = CommandPalette::new();
        palette.query = "split".to_string();
        let filtered = palette.filtered_rows();
        assert!(filtered.len() >= 2);
        for (_, row) in &filtered {
            assert!(row.title().to_lowercase().contains("split"));
        }
    }

    #[test]
    fn test_filtered_commands_case_insensitive() {
        let mut palette = CommandPalette::new();
        palette.query = "QUIT".to_string();
        let filtered = palette.filtered_rows();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].1.title(), "Quit");
    }

    #[test]
    fn test_fuzzy_matching() {
        let mut palette = CommandPalette::new();
        palette.query = "nt".to_string(); // Should match "New Tab", "Next Tab", etc.
        let filtered = palette.filtered_rows();
        assert!(!filtered.is_empty());
    }

    #[test]
    fn test_set_query_resets_selection_and_scroll() {
        let mut palette = CommandPalette::new();
        palette.selected_index = 5;
        palette.scroll_offset = 3;
        palette.set_query("test".to_string());
        assert_eq!(palette.selected_index, 0);
        assert_eq!(palette.scroll_offset, 0);
    }

    #[test]
    fn test_move_selection_down() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        assert_eq!(palette.selected_index, 0);
        palette.move_selection_down();
        assert_eq!(palette.selected_index, 1);
        palette.move_selection_down();
        assert_eq!(palette.selected_index, 2);
    }

    #[test]
    fn test_move_selection_down_boundary() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        let count = palette.filtered_rows().len();
        palette.selected_index = count - 1;
        palette.move_selection_down();
        assert_eq!(palette.selected_index, count - 1);
    }

    #[test]
    fn test_move_selection_up() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        palette.selected_index = 3;
        palette.move_selection_up();
        assert_eq!(palette.selected_index, 2);
    }

    #[test]
    fn test_move_selection_up_boundary() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        palette.move_selection_up();
        assert_eq!(palette.selected_index, 0);
    }

    #[test]
    fn test_get_selected_action() {
        let palette = CommandPalette::new();
        let action = palette.get_selected_action();
        assert!(action.is_some());
        // First command is "New Tab"
        assert_eq!(action.unwrap(), PaletteAction::TabCreate);
    }

    #[test]
    fn test_get_selected_action_with_filter() {
        let mut palette = CommandPalette::new();
        palette.set_query("quit".to_string());
        let action = palette.get_selected_action();
        assert_eq!(action, Some(PaletteAction::Quit));
    }

    #[test]
    fn test_scroll_offset_on_move_down() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        for _ in 0..MAX_VISIBLE_RESULTS {
            palette.move_selection_down();
        }
        assert!(palette.scroll_offset > 0);
    }

    #[test]
    fn test_hit_test_outside() {
        let palette = CommandPalette::new();
        assert!(palette.hit_test(0.0, 0.0, 1200.0, 1.0).is_err());
    }

    #[test]
    fn test_fuzzy_score_basic() {
        assert!(fuzzy_score("nt", "New Tab").is_some());
        assert!(fuzzy_score("xyz", "New Tab").is_none());
        assert!(fuzzy_score("", "New Tab").is_some());
    }

    #[test]
    fn test_fuzzy_score_ordering() {
        // "New Tab" should score higher than "Next Tab" for "net" because of word boundary
        let score_new = fuzzy_score("net", "New Tab").unwrap_or(-100);
        let score_next = fuzzy_score("net", "Next Tab").unwrap_or(-100);
        // Both should match
        assert!(score_new > -100);
        assert!(score_next > -100);
    }

    #[test]
    fn enter_fonts_mode_switches_to_font_list() {
        let mut palette = CommandPalette::new();
        palette.set_enabled(true);
        palette.set_query("ab".to_string());
        palette.selected_index = 2;

        let fonts = vec![
            "JetBrains Mono".to_string(),
            "Fira Code".to_string(),
            "Cascadia Code".to_string(),
        ];
        palette.enter_fonts_mode(fonts);

        // Query cleared, selection reset, full list visible.
        assert!(palette.query.is_empty());
        assert_eq!(palette.selected_index, 0);
        assert_eq!(palette.filtered_rows().len(), 3);
        // Every row is a Font row, so no executable action.
        assert!(palette.get_selected_action().is_none());
    }

    #[test]
    fn fonts_mode_filters_by_fuzzy_score() {
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode(vec![
            "JetBrains Mono".to_string(),
            "Fira Code".to_string(),
            "Cascadia Code".to_string(),
        ]);
        palette.set_query("cas".to_string());
        let filtered = palette.filtered_rows();
        assert!(filtered.iter().any(|(_, r)| r.title() == "Cascadia Code"));
        assert!(filtered.iter().all(|(_, r)| {
            r.title().to_lowercase().contains('c')
                && r.title().to_lowercase().contains('a')
                && r.title().to_lowercase().contains('s')
        }));
    }

    #[test]
    fn fonts_mode_row_has_no_shortcut_column() {
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode(vec!["Fira Code".to_string()]);
        let filtered = palette.filtered_rows();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].1.shortcut(), "");
    }

    #[test]
    fn set_enabled_resets_fonts_mode_to_commands() {
        // Re-opening the palette with the keyboard must drop any stale
        // font list — reopening otherwise would land the user on fonts
        // they saw yesterday, which is surprising.
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode(vec!["Fira Code".to_string()]);
        palette.enabled = true;
        palette.set_enabled(false);
        palette.set_enabled(true);
        assert!(matches!(palette.mode, PaletteMode::Commands));
        // Commands list is back (non-empty modulo adaptive-theme filter).
        assert!(!palette.filtered_rows().is_empty());
    }

    #[test]
    fn get_selected_font_returns_family_in_fonts_mode() {
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode(vec![
            "JetBrains Mono".to_string(),
            "Fira Code".to_string(),
        ]);
        // First row (sorted alphabetically by fuzzy_score tie-break:
        // both score 0 with empty query, so first-inserted wins).
        let selected = palette.get_selected_font();
        assert!(selected.is_some());
        // The returned name must be one of the inputs, irrespective
        // of fuzzy-sort ordering.
        let s = selected.unwrap();
        assert!(s == "JetBrains Mono" || s == "Fira Code");
    }

    #[test]
    fn get_selected_font_none_in_commands_mode() {
        let palette = CommandPalette::new();
        // Default mode is Commands; no font to copy.
        assert!(palette.get_selected_font().is_none());
    }

    #[test]
    fn get_selected_font_none_when_empty_filter() {
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode(vec!["Fira Code".to_string()]);
        palette.set_query("zzzz".to_string());
        // Query doesn't match anything → no selected font.
        assert!(palette.get_selected_font().is_none());
    }

    // Scrollbar geometry + fade math live in `renderer::scrollbar` and
    // are tested there. The tests below cover the palette's own contract:
    // the scrollbar only surfaces after the user actually scrolls, and
    // resets when the list reshapes.

    #[test]
    fn scrollbar_hidden_until_first_scroll() {
        // Long list, palette just opened — no scroll event has happened,
        // so the fade timer is `None` and the scrollbar stays invisible
        // despite the list being taller than the visible window.
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode((0..50).map(|i| format!("Family {i:02}")).collect());
        assert!(palette.last_scroll_time.is_none());
    }

    #[test]
    fn scrollbar_triggered_only_when_offset_actually_changes() {
        // The first few `move_selection_down` calls don't change
        // `scroll_offset` (selection walks within the visible window).
        // Only when selection crosses the window boundary does
        // `scroll_offset` bump, and only then does the scrollbar wake.
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode((0..50).map(|i| format!("Family {i:02}")).collect());
        for _ in 0..MAX_VISIBLE_RESULTS {
            palette.move_selection_down();
        }
        // At this point selection has just crossed into scroll territory.
        assert!(palette.last_scroll_time.is_some());
    }

    #[test]
    fn scrollbar_timer_reset_on_query_change() {
        // Typing re-filters the list, which can shrink it below the
        // visible window. Any stale scrollbar timer must clear so a
        // leftover thumb doesn't linger over the new short list.
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode((0..50).map(|i| format!("Family {i:02}")).collect());
        for _ in 0..MAX_VISIBLE_RESULTS {
            palette.move_selection_down();
        }
        assert!(palette.last_scroll_time.is_some());
        palette.set_query("Family 00".to_string());
        assert!(palette.last_scroll_time.is_none());
    }

    #[test]
    fn scrollbar_timer_reset_on_palette_reopen() {
        // Closing and re-opening the palette must drop any lingering
        // scrollbar state so the user doesn't see a fading thumb on a
        // fresh palette.
        let mut palette = CommandPalette::new();
        palette.enter_fonts_mode((0..50).map(|i| format!("Family {i:02}")).collect());
        for _ in 0..MAX_VISIBLE_RESULTS {
            palette.move_selection_down();
        }
        palette.set_enabled(false);
        palette.set_enabled(true);
        assert!(palette.last_scroll_time.is_none());
    }

    #[test]
    fn list_fonts_command_is_present_and_actionable() {
        // Confirms `List Fonts` shows up in the command list and
        // reports the correct action when selected.
        let mut palette = CommandPalette::new();
        palette.set_query("list fonts".to_string());
        let filtered = palette.filtered_rows();
        assert!(!filtered.is_empty());
        assert_eq!(filtered[0].1.title(), "List Fonts");
        palette.selected_index = 0;
        assert_eq!(
            palette.get_selected_action(),
            Some(PaletteAction::ListFonts)
        );
    }
}
