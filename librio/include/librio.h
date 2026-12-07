#ifndef LIBRIO_H
#define LIBRIO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct rio_engine rio_engine_t;
typedef struct rio_surface rio_surface_t;
typedef struct rio_render_state rio_render_state_t;

typedef size_t rio_surface_id_t;

#define RIO_ACTION_SET_TITLE 0u
#define RIO_ACTION_RING_BELL 1u
#define RIO_ACTION_CURSOR_BLINKING_CHANGE 2u
/* OSC 9;4 progress: data_a is the ConEmu state (0 remove, 1 set, 2 error,
   3 indeterminate, 4 paused), data_b the 0-100 value. */
#define RIO_ACTION_PROGRESS 3u
/* OSC 133: a shell command finished (D after C). data_a is its exit
   status as a signed 32-bit value in two's complement (read it as
   (int32_t)data_a), or RIO_EXIT_STATUS_NONE (INT32_MIN) when the shell
   sent none; data_b is how long it ran, in milliseconds. */
#define RIO_ACTION_COMMAND_FINISHED 4u
#define RIO_EXIT_STATUS_NONE 0x80000000u
/* A program asked for a desktop notification (OSC 9 or OSC 777 notify):
   title is its title ("" when it sent none, never NULL), subtitle its
   body (never empty). Control, bidirectional and invisible characters are
   taken out, and both are cut at a UTF-8 character boundary to at most
   RIO_NOTIFICATION_TITLE_MAX and RIO_NOTIFICATION_BODY_MAX bytes. A
   surface sends at most one a second and the same one at most once in
   five seconds; when to show one is the host's call. */
#define RIO_ACTION_DESKTOP_NOTIFICATION 5u
#define RIO_NOTIFICATION_TITLE_MAX 64u
#define RIO_NOTIFICATION_BODY_MAX 256u

/* OSC 7501 program status (see program_status_cb). `event` is REPORT,
   or a lifecycle event after which the host drops records: on
   PROMPT_START (OSC 133 A) drop `working` and `blocked` records (and
   optionally `idle`), keeping `done` and `error`; on RESET (RIS) drop
   every record. When the child process exits (close_surface_cb), the
   spec also drops `working` and `blocked` records. librio validates
   reports against the spec and keeps no records itself, and sends
   lifecycle events only once the surface has reported status. */
#define RIO_PROGRAM_STATUS_REPORT 0u
#define RIO_PROGRAM_STATUS_PROMPT_START 1u
#define RIO_PROGRAM_STATUS_RESET 2u

#define RIO_PROGRAM_STATE_IDLE 0u
#define RIO_PROGRAM_STATE_WORKING 1u
#define RIO_PROGRAM_STATE_DONE 2u
#define RIO_PROGRAM_STATE_BLOCKED 3u
#define RIO_PROGRAM_STATE_ERROR 4u
/* Remove the record at `id` and everything beneath it; with no `id`,
   every record on the surface. */
#define RIO_PROGRAM_STATE_CLEAR 5u

#define RIO_PROGRAM_KIND_NONE 0u
#define RIO_PROGRAM_KIND_PERMISSION 1u
#define RIO_PROGRAM_KIND_QUESTION 2u
#define RIO_PROGRAM_KIND_AUTH 3u

#define RIO_COLOR_NAMED 0u
#define RIO_COLOR_INDEXED 1u
#define RIO_COLOR_RGB 2u
/* An absent color (value and rgb are zero). Returned by
 * rio_render_state_cell_underline_color for cells without an explicit
 * underline color, and as the fg/bg of a missing cell. */
#define RIO_COLOR_NONE 3u

#define RIO_KEY_CHAR 0u
#define RIO_KEY_ENTER 1u
#define RIO_KEY_TAB 2u
#define RIO_KEY_BACKSPACE 3u
#define RIO_KEY_ESCAPE 4u
#define RIO_KEY_UP 5u
#define RIO_KEY_DOWN 6u
#define RIO_KEY_LEFT 7u
#define RIO_KEY_RIGHT 8u
#define RIO_KEY_HOME 9u
#define RIO_KEY_END 10u
#define RIO_KEY_PAGE_UP 11u
#define RIO_KEY_PAGE_DOWN 12u
#define RIO_KEY_INSERT 13u
#define RIO_KEY_DELETE 14u
#define RIO_KEY_F 15u
/* No key: an event that carries only text, such as an input method commit. */
#define RIO_KEY_NONE 16u
/* Modifier keys as keys; reported only in kitty report-all mode. */
#define RIO_KEY_CAPS_LOCK 17u
#define RIO_KEY_SHIFT_LEFT 18u
#define RIO_KEY_SHIFT_RIGHT 19u
#define RIO_KEY_CONTROL_LEFT 20u
#define RIO_KEY_CONTROL_RIGHT 21u
#define RIO_KEY_ALT_LEFT 22u
#define RIO_KEY_ALT_RIGHT 23u
#define RIO_KEY_SUPER_LEFT 24u
#define RIO_KEY_SUPER_RIGHT 25u
/* A numpad key; codepoint is the symbol on it: '0' to '9', '.', '/', '*',
 * '-', '+', '=', or '\r' for Enter. Sent apart from the main keys, it gets
 * its own codes in application keypad mode (DECKPAM) and in kitty mode. */
#define RIO_KEY_KEYPAD 26u

#define RIO_KEY_ACTION_PRESS 0u
#define RIO_KEY_ACTION_REPEAT 1u
#define RIO_KEY_ACTION_RELEASE 2u

#define RIO_SELECTION_SIMPLE 0u
#define RIO_SELECTION_WORD 1u
#define RIO_SELECTION_LINE 2u
#define RIO_SELECTION_BLOCK 3u

/* rio_render_state_cursor_shape: DECSCUSR shape, or HIDDEN when the program
   hid the cursor (DECTCEM) or the view is scrolled into history. */
#define RIO_CURSOR_BLOCK 0u
#define RIO_CURSOR_UNDERLINE 1u
#define RIO_CURSOR_BEAM 2u
#define RIO_CURSOR_HIDDEN 3u

#define RIO_MOD_SHIFT (1u << 0)
#define RIO_MOD_CTRL (1u << 1)
#define RIO_MOD_ALT (1u << 2)
#define RIO_MOD_SUPER (1u << 3)

typedef struct {
  uint32_t tag;
  /* Valid only for the duration of the callback. Their meaning depends
     on tag (see RIO_ACTION_*); NULL for tags that carry no text. */
  const char *title;
  const char *subtitle;
  /* Numeric payload; meaning depends on tag (see RIO_ACTION_*). */
  uint32_t data_a;
  uint32_t data_b;
} rio_action_s;

/* Strings are UTF-8, NULL when absent, and valid only for the duration
   of the callback. Each report replaces its record wholesale. */
typedef struct {
  uint32_t event;    /* RIO_PROGRAM_STATUS_*; fields below for REPORT only */
  uint32_t state;    /* RIO_PROGRAM_STATE_* */
  uint32_t kind;     /* RIO_PROGRAM_KIND_*; non-NONE only when BLOCKED */
  int32_t progress;  /* 0-100, or -1 when absent (indeterminate) */
  const char *id;    /* slash-separated record path; NULL = root record */
  const char *app;   /* stable program id, e.g. "cargo", "claude-code" */
  const char *msg;   /* one human-readable line */
  const char *title; /* short label for the record */
} rio_program_status_s;

typedef struct {
  void *userdata;
  /* May fire on librio's PTY IO thread, or synchronously inside any
     rio_surface_* call that changes what is shown. Callbacks must only
     flag or schedule work; calling back into rio_* from inside a callback
     is undefined behavior. wakeup_cb may not be repeated for later output
     until the next rio_render_state_update: clear a "needs render" flag
     before that call, not after, or a wakeup between the two is lost. */
  void (*wakeup_cb)(void *userdata, rio_surface_id_t surface);
  void (*action_cb)(void *userdata, rio_surface_id_t surface, rio_action_s action);
  void (*clipboard_write_cb)(void *userdata, rio_surface_id_t surface, uint8_t kind,
                             const char *utf8);
  void (*close_surface_cb)(void *userdata, rio_surface_id_t surface);
  /* OSC 7501. NULL to ignore program status: the terminal then also
     leaves the support query (OSC 7501 ; ?) unanswered. */
  void (*program_status_cb)(void *userdata, rio_surface_id_t surface,
                            const rio_program_status_s *status);
  /* Glyph Protocol payload formats the host draws, as RIO_GLYPH_FORMAT_*
     bits; programs are offered exactly these. Zero, or a NULL
     glyph_query_cb, leaves the protocol off: its probe goes unanswered.
     Cells keep the registration they were printed with: read it with
     rio_render_state_cell_glyph. */
  uint32_t glyph_formats;
  /* A program asked what draws cp (Glyph Protocol q). Called from the
     parser with the terminal locked, so keep it short (queue and
     return) and call nothing in librio from it but
     rio_surface_glyph_query_pending/reply. Answer with
     rio_surface_glyph_query_reply, once per query and in order, here
     or later from any thread; replies made after the query wait for
     its answer. Past 1024 waiting, librio answers the oldest itself
     with reason=unknown, so answer the codepoint
     rio_surface_glyph_query_pending reports, not the one given here. */
  void (*glyph_query_cb)(void *userdata, rio_surface_id_t surface, uint32_t cp);
  /* Bytes the terminal sends to the program (key encodings, mouse reports,
     replies to queries). Only builds without a PTY call it; with a PTY the
     bytes go to the child. Called synchronously inside the rio_surface_*
     call that produced them, in order, and maybe with the terminal locked:
     copy the bytes and return, and call nothing in librio from it.
     `bytes` is valid only for the call. Program output goes the other way
     through rio_surface_inject_output. */
  void (*output_cb)(void *userdata, rio_surface_id_t surface,
                    const uint8_t *bytes, size_t len);
} rio_runtime_config_s;

#define RIO_GLYPH_FORMAT_GLYF (1u << 0)
#define RIO_GLYPH_FORMAT_COLRV0 (1u << 1)
#define RIO_GLYPH_FORMAT_COLRV1 (1u << 2)
#define RIO_GLYPH_FORMAT_VG (1u << 3)

typedef struct {
  /* NULL means $SHELL, falling back to /bin/sh. */
  const char *shell;
  /* NULL or "inherit" means the current directory; "home" and a leading ~
     mean the home directory. One a shell can't start in falls back to the
     current directory. */
  const char *working_dir;
  uint16_t cols;
  uint16_t rows;
  uint16_t pixel_width;
  uint16_t pixel_height;
  size_t scrollback;
  /* Arguments for the program, after argv[0]. NULL/0 means none. These reach
   * the child through execvp as separate argv entries, so a host with a
   * command to run can spawn it instead of typing it into the terminal:
   * nothing here is ever read by a shell's line editor. */
  const char *const *args;
  size_t args_len;
} rio_surface_config_s;

typedef struct {
  /* Original form: RIO_COLOR_NAMED / _INDEXED / _RGB. `value` holds the
     named-color id or palette index for the first two. Kind
     RIO_COLOR_NONE means no color at all: value and r/g/b are zero and
     nothing should be drawn from them. */
  uint8_t kind;
  uint16_t value;
  /* The resolved RGB for every kind except RIO_COLOR_NONE, so a CPU
     renderer can read r/g/b directly without owning a palette. */
  uint8_t r;
  uint8_t g;
  uint8_t b;
} rio_color_s;

typedef struct {
  uint32_t codepoint;
  rio_color_s fg;
  rio_color_s bg;
  uint16_t style_flags;
} rio_cell_s;

/* Bit assignments for rio_cell_s.style_flags. Bits 6-10 are the
 * underline kind; at most one is set. At most one blink bit is set.
 * Bits 14-15 are the RIO_CELL_* markers, not styles.
 *
 * rio_cell_s.fg/bg are exported pre-swap: when RIO_STYLE_INVERSE is
 * set the host swaps them when drawing, as rio's own renderer does. */
#define RIO_STYLE_INVERSE (1u << 0)
#define RIO_STYLE_BOLD (1u << 1)
#define RIO_STYLE_ITALIC (1u << 2)
#define RIO_STYLE_DIM (1u << 3)
#define RIO_STYLE_HIDDEN (1u << 4)
#define RIO_STYLE_STRIKEOUT (1u << 5)
#define RIO_STYLE_UNDERLINE (1u << 6)
#define RIO_STYLE_DOUBLE_UNDERLINE (1u << 7)
#define RIO_STYLE_UNDERCURL (1u << 8)
#define RIO_STYLE_DOTTED_UNDERLINE (1u << 9)
#define RIO_STYLE_DASHED_UNDERLINE (1u << 10)
#define RIO_STYLE_SLOW_BLINK (1u << 11)
#define RIO_STYLE_RAPID_BLINK (1u << 12)

typedef struct {
  uint8_t r;
  uint8_t g;
  uint8_t b;
} rio_rgb_s;

/* A color scheme, limited to what the engine itself resolves: the 16 ANSI
 * slots plus the named defaults. Selection/cursor rendering colors stay
 * host-side; `cursor` here covers cells that reference the cursor color. */
typedef struct {
  /* ANSI 0-7 normal, 8-15 bright. */
  rio_rgb_s ansi[16];
  rio_rgb_s foreground;
  rio_rgb_s background;
  rio_rgb_s cursor;
} rio_colors_s;

typedef struct {
  uint16_t line;
  uint16_t column;
} rio_cursor_s;

typedef struct {
  bool active;
  uint16_t start_line;
  uint16_t start_col;
  uint16_t end_line;
  uint16_t end_col;
  bool is_block;
} rio_selection_s;

/* A key event as the platform delivered it.
 *
 * The host reports what happened and librio decides what the terminal
 * receives, because that depends on state the host does not track:
 * application cursor mode, the kitty keyboard flags, and modifyOtherKeys.
 */
typedef struct {
  /* RIO_KEY_ACTION_*. Releases are dropped unless the program running in the
   * terminal asked for key event types. */
  uint32_t action;
  /* RIO_KEY_*, naming the key with no shift applied: shift+a is
   * RIO_KEY_CHAR with codepoint 'a', and the "A" belongs in text. */
  uint32_t tag;
  uint32_t codepoint;
  /* 1 to 12 when tag is RIO_KEY_F. */
  uint8_t function_key;
  /* Every modifier held, as RIO_MOD_*. */
  uint8_t mods;
  /* Modifiers the platform already spent producing text, so they are not
   * encoded twice. Zero when the platform cannot say. */
  uint8_t consumed_mods;
  /* Whether an input method owns the key right now. Nothing is encoded; the
   * text arrives when composition commits. */
  bool composing;
  /* What the platform produced for this key, UTF-8, after any dead key or
   * input method composition. May be NULL. */
  const char *text;
  size_t text_len;
} rio_key_event_s;

/* Hosts on Linux should ignore SIGPIPE: internal wake pipes written from
 * signal handlers expect EPIPE. On macOS/BSD the sockets opt out per-fd. */
rio_engine_t *rio_engine_new(const rio_runtime_config_s *config);
void rio_engine_free(rio_engine_t *engine);

/* Replace the palette used to resolve named/indexed cell colors, process-wide.
 * NULL restores Rio's default theme. Dim variants derive from the new palette.
 * The host owns redraw: repaint every surface after this (cells re-resolve on
 * the next rio_render_state_cell read; no re-snapshot needed). */
void rio_set_colors(const rio_colors_s *colors);

rio_surface_t *rio_surface_new(rio_engine_t *engine,
                               const rio_surface_config_s *config);
/* The codepoint of the oldest glyph_query_cb query still unanswered, in
 * *cp, so a host can answer every waiting one in a single pass. False
 * when none is waiting. */
bool rio_surface_glyph_query_pending(const rio_surface_t *surface, uint32_t *cp);
/* Answer the oldest glyph_query_cb query for this surface: system says
 * whether the host's fonts draw its codepoint. Any thread, but not from
 * inside another librio callback. False when no query is waiting. */
bool rio_surface_glyph_query_reply(const rio_surface_t *surface, bool system);
void rio_surface_free(rio_surface_t *surface);
rio_surface_id_t rio_surface_id(const rio_surface_t *surface);
/* Pid of the spawned program, for identity and diagnostics only. Do not
 * signal it on teardown: rio_surface_free already hangs up the process
 * group and an internal reader escalates SIGHUP -> SIGKILL and reaps, so
 * a host-side killpg() races that escalation and can hit a recycled pid.
 * On Windows it is the conpty child's process id. 0 when the surface has
 * no PTY or the pid was unavailable. */
uint32_t rio_surface_child_pid(const rio_surface_t *surface);
/* Deliver SIGHUP to the child's process group through its lifecycle
 * guard: a no-op after the child was reaped, so it never signals a
 * recycled pid or races the internal escalation. Returns true when
 * delivery succeeded (unix with a PTY only). */
bool rio_surface_hangup_child(const rio_surface_t *surface);

/* Input entry points are callable from any thread. */
void rio_surface_text(rio_surface_t *surface, const char *bytes, size_t len);
/* Paste `bytes` (UTF-8), bracketed when the program has enabled mode 2004.
 * Control bytes are sent as spaces, so a paste can't end its bracket or act
 * as tty input; unbracketed, LF is sent as CR. */
void rio_surface_paste(rio_surface_t *surface, const char *bytes, size_t len);
/* Whether `bytes` can be pasted without asking the user: bracketed, only a
 * bracketed paste end is suspect; otherwise any line break is too, since
 * each line would run. A host that confirms such pastes asks when false. */
bool rio_surface_paste_is_safe(const rio_surface_t *surface, const char *bytes,
                               size_t len);
/* Terminal modes for input decisions the host makes on its own: bit 0 mouse
 * reporting, bit 1 application cursor keys, bit 2 alternate screen, bit 3
 * bracketed paste. */
uint32_t rio_surface_mode_bits(const rio_surface_t *surface);
/* Returns true when the event was consumed and encoded to the PTY. */
bool rio_surface_key(rio_surface_t *surface, const rio_key_event_s *event);
/* Whether the surface has keyboard focus. A change is reported to a program
 * that asked for focus events (DECSET 1004) as CSI I / CSI O, and a program
 * that enables them is told the current state at once; nothing else is
 * sent, and a repeated value is ignored. A surface starts unfocused. Report
 * the host's own tab and split switches too: a surface the user is not
 * looking at is unfocused to its program. Unlike input, this never scrolls
 * the view or clears the selection. */
void rio_surface_set_focus(rio_surface_t *surface, bool focused);
/* Whether alt acts as meta, prefixing with ESC, instead of letting the text
 * the platform produced through. Defaults to true, as terminals do: it is the
 * difference between alt+d deleting a word and inserting a character. */
void rio_surface_set_alt_is_meta(rio_surface_t *surface, bool enabled);
/* Grapheme cluster processing (DEC private mode 2027) as the default for
 * cell layout. On by default; embedders whose renderers assume legacy
 * wcwidth layout can turn it off. A program's DECSET/DECRST still wins at
 * runtime, and RIS restores this configured default. */
void rio_surface_set_grapheme_clustering(rio_surface_t *surface, bool enabled);
/* Whether the host breaks shaping runs around the cursor cell, as a
 * renderer does so a ligature under the cursor shows its characters one
 * by one. On by default: a cursor move then marks the row it left and
 * the row it is on dirty where the break changes glyphs. A host that
 * shapes rows the same wherever the cursor is turns this off, and a
 * cursor move marks no row. */
void rio_surface_set_cursor_shaping_break(rio_surface_t *surface, bool enabled);
void rio_surface_resize(rio_surface_t *surface, uint16_t cols, uint16_t rows,
                        uint16_t pixel_width, uint16_t pixel_height);
void rio_surface_scroll(rio_surface_t *surface, int32_t delta_lines);
/* A wheel scroll, dispatched by librio: a mouse report when the program
   asked for mouse events, cursor keys on the alternate screen with
   alternate-scroll on, otherwise the scrollback view. `lines` is positive
   for scrolling up; `col`/`row` are the cell under the pointer. Returns
   true when the program consumed it. */
bool rio_surface_scroll_wheel(rio_surface_t *surface, int32_t lines,
                              uint16_t col, uint16_t row, uint8_t mods);

/* Report a mouse button press/release to the program when it asked for mouse
   events (DEC 1000/1002/1003, SGR/UTF8/X10). `button` is 0=left, 1=middle,
   2=right; `mods` uses the same bits as rio_surface_scroll_wheel. Returns
   true when a report reached the program (the host should then skip its own
   selection); false when nothing grabs the mouse, or shift bypasses to a
   local selection. */
bool rio_surface_mouse_button(rio_surface_t *surface, uint16_t col, uint16_t row,
                              uint8_t button, bool pressed, uint8_t mods);

/* Report pointer motion for button-event (1002, a button held) / any-event
   (1003, bare motion) modes. `button` is 0/1/2 for the button held during a
   drag, or 3 for none. Returns true when a report was emitted. */
bool rio_surface_mouse_motion(rio_surface_t *surface, uint16_t col, uint16_t row,
                              uint8_t button, uint8_t mods);

/* `side_right` is true when the pointer sits in the right half of the cell.
   It decides whether that cell falls inside the selection, so a drag can
   reach the cells at both ends. */
void rio_surface_selection_begin(rio_surface_t *surface, int32_t viewport_line,
                                 uint16_t col, uint8_t kind, bool side_right);
void rio_surface_selection_update(rio_surface_t *surface, int32_t viewport_line,
                                  uint16_t col, bool side_right);
void rio_surface_selection_clear(rio_surface_t *surface);
/* Returns NULL when nothing is selected. Free with rio_text_free. */
char *rio_surface_selection_text(const rio_surface_t *surface);

/* Session persistence: current working directory (OSC 7), NULL if unknown.
 * Free with rio_text_free. */
char *rio_surface_working_dir(const rio_surface_t *surface);
/* Foreground process name (the running program), NULL without a PTY.
 * Free with rio_text_free. */
char *rio_surface_foreground_process_name(const rio_surface_t *surface);
/* Inject bytes into the terminal DISPLAY (not the PTY input), for replaying
 * persisted scrollback on restore. Without a PTY this is how program
 * output enters: the parser keeps its state across calls, so a sequence
 * may be split anywhere. */
void rio_surface_inject_output(rio_surface_t *surface, const char *bytes,
                               size_t len);
/* Whole buffer (scrollback + screen) as UTF-8 text, for persist/replay.
 * Free with rio_text_free. */
char *rio_surface_dump(const rio_surface_t *surface);

void rio_text_free(char *text);

/* Render-state calls must all come from one thread. Use one render state
 * per surface: rio_render_state_update consumes the surface's dirty rows,
 * so a second render state on the same surface can miss row updates. */
rio_render_state_t *rio_render_state_new(const rio_surface_t *surface);
void rio_render_state_free(rio_render_state_t *state);
void rio_render_state_update(rio_render_state_t *state);
uint16_t rio_render_state_lines(const rio_render_state_t *state);
uint16_t rio_render_state_columns(const rio_render_state_t *state);
bool rio_render_state_row_dirty(const rio_render_state_t *state, uint16_t line);
void rio_render_state_reset_dirty(rio_render_state_t *state);
/* Set in rio_cell_s.style_flags when the cell carries attached cluster
 * codepoints (combining marks, or a DEC-2027 grapheme cluster) beyond
 * `codepoint`. Fetch the full text with rio_render_state_cell_cluster
 * and draw that instead of the base char. Style flags proper occupy
 * bits 0-12 (RIO_STYLE_*); this is bit 15. */
#define RIO_CELL_HAS_CLUSTER (1u << 15)

/* Write the full text of a cell (base codepoint plus attached cluster
 * codepoints) as UTF-32 into `out` (capacity `cap` code units).
 * Returns the total codepoint count, which may exceed `cap` (call
 * again with a larger buffer); 0 for plain cells. */
size_t rio_render_state_cell_cluster(const rio_render_state_t *state,
                                     uint16_t line, uint16_t column,
                                     uint32_t *out, size_t cap);

/* Measure the first grapheme cluster in a UTF-32 buffer: returns the
 * number of codepoints the cluster spans and writes its terminal cell
 * width to `out_width` when non-null (2 for wide, 1 for narrow, 0 for
 * bare zero-width marks); 0 codepoints for a null or empty buffer. Same segmentation and width rules as printing
 * under grapheme clustering (DEC mode 2027). The buffer must contain
 * a complete first cluster or the logical end of the text. Values
 * that are not Unicode scalars measure as one single-width codepoint
 * when first and terminate the cluster when later. */
size_t rio_cluster_width(const uint32_t *codepoints, size_t len,
                         uint8_t *out_width);

/* The cell at (line, column). A NULL state or out-of-range query returns
 * a blank cell whose fg/bg have kind RIO_COLOR_NONE, so a miss is never
 * mistaken for a real black cell; real cells always carry a drawable
 * fg/bg kind. */
rio_cell_s rio_render_state_cell(const rio_render_state_t *state, uint16_t line,
                                 uint16_t column);
/* Set in rio_cell_s.style_flags when the cell carries an explicit SGR 58
 * underline color; fetch it with rio_render_state_cell_underline_color.
 * Without this bit, draw the underline in the color used for the glyph:
 * the fallback rio's own renderer applies. This is bit 14. */
#define RIO_CELL_HAS_UNDERLINE_COLOR (1u << 14)
/* The cell's explicit SGR 58 underline color, or kind RIO_COLOR_NONE
 * when the cell has none (also for a NULL state, an out-of-range cell,
 * or an internal error); see RIO_CELL_HAS_UNDERLINE_COLOR. */
rio_color_s rio_render_state_cell_underline_color(const rio_render_state_t *state,
                                                  uint16_t line, uint16_t column);
/* The Glyph Protocol registration a cell was printed with, as a version
 * that always means the same glyph within this surface (so it can key a
 * raster cache; one shared across surfaces keys on the surface too).
 * Programs can register a new version every frame, so bound the cache.
 * False for every other cell, or when the host draws no formats. */
bool rio_render_state_cell_glyph(const rio_render_state_t *state, uint16_t line,
                                 uint16_t column, uint32_t *version);
rio_cursor_s rio_render_state_cursor(const rio_render_state_t *state);
/* RIO_CURSOR_*; see the defines. */
uint8_t rio_render_state_cursor_shape(const rio_render_state_t *state);

/* This frame's dynamic (OSC 10/11/12) default colors. `which`: 0 =
 * foreground, 1 = background, 2 = cursor. Writes the resolved RGB into
 * `out` and returns true when the program has set that color via OSC;
 * returns false and leaves `out` untouched when unset (including after an
 * OSC 110/111/112 reset), so the host falls back to its own scheme. */
bool rio_render_state_dynamic_color(const rio_render_state_t *state,
                                    uint8_t which, rio_rgb_s *out);

size_t rio_render_state_display_offset(const rio_render_state_t *state);
bool rio_render_state_alt_screen(const rio_render_state_t *state);

/* The embedded symbols-only Nerd Font (TTF), static for the process.
 * Without the nerd-font feature (RIO_FEATURE_NERD_FONT unset) *len is 0
 * and the result NULL. */
const uint8_t *rio_symbols_nerd_font(size_t *len);

/* A kitty image placement resolved to pixels. x/y are relative to the
 * grid origin (add your padding); src_* is the normalized source
 * rectangle (origin + size) to crop from the image. */
typedef struct {
  uint32_t image_id;
  int32_t z_index;
  float x;
  float y;
  float width;
  float height;
  float src_x;
  float src_y;
  float src_w;
  float src_h;
} rio_kitty_placement_s;

size_t rio_render_state_kitty_count(const rio_render_state_t *state);
bool rio_render_state_kitty_placement(const rio_render_state_t *state,
                                      size_t index, float cell_width,
                                      float cell_height,
                                      rio_kitty_placement_s *out);
bool rio_render_state_kitty_image_info(const rio_render_state_t *state,
                                       uint32_t image_id, uint32_t *out_width,
                                       uint32_t *out_height,
                                       uint64_t *out_stamp);
size_t rio_render_state_kitty_image_rgba(const rio_render_state_t *state,
                                         uint32_t image_id, uint8_t *buf,
                                         size_t cap);

/* Image protocols, for rio_image_placement_s.protocol and the
 * rio_render_state_image_* lookups. Ids are only unique within one. */
#define RIO_IMAGE_PROTOCOL_KITTY 0u
/* Sixel and iTerm2 inline images, which share one store. */
#define RIO_IMAGE_PROTOCOL_INLINE 1u

/* Image layers, for rio_image_placement_s.layer. Draw in this order:
 * images below the background, cell backgrounds, images below the text,
 * text, images above the text; within a layer by z-index. */
#define RIO_IMAGE_LAYER_BELOW_BACKGROUND 0u
#define RIO_IMAGE_LAYER_BELOW_TEXT 1u
#define RIO_IMAGE_LAYER_ABOVE_TEXT 2u

/* One rectangle of one image, of any protocol, resolved to viewport
 * pixels. x/y are relative to the grid origin (add your padding); src_*
 * is the normalized source rectangle (origin + size) to crop from the
 * image. Cache textures by (protocol, image_id, image_stamp): the stamp
 * changes whenever the image's pixels do, and is never 0 while they are
 * available, so 0 can stand for "no texture yet". */
typedef struct {
  uint64_t image_id;
  uint64_t image_stamp;
  int32_t z_index;
  uint8_t protocol;
  uint8_t layer;
  float x;
  float y;
  float width;
  float height;
  float src_x;
  float src_y;
  float src_w;
  float src_h;
} rio_image_placement_s;

/* Every image placement in the last snapshot, visible or not, in draw
 * order (by z-index, lowest first; sixel/iTerm2 under kitty at the same
 * z). The kitty-only calls above are a subset of this list: draw from
 * one or the other, never both, or kitty images are drawn twice. Later
 * versions may add protocols; skip a placement whose protocol you don't
 * know. */
size_t rio_render_state_image_count(const rio_render_state_t *state);
/* Changes when an update changes the placement list or moves it on
 * screen; compare for equality to skip rebuilding a draw list. */
uint64_t
rio_render_state_image_placements_generation(const rio_render_state_t *state);
bool rio_render_state_image_placement(const rio_render_state_t *state,
                                      size_t index, float cell_width,
                                      float cell_height,
                                      rio_image_placement_s *out);
bool rio_render_state_image_info(const rio_render_state_t *state,
                                 uint8_t protocol, uint64_t image_id,
                                 uint32_t *out_width, uint32_t *out_height,
                                 uint64_t *out_stamp);
size_t rio_render_state_image_rgba(const rio_render_state_t *state,
                                   uint8_t protocol, uint64_t image_id,
                                   uint8_t *buf, size_t cap);

typedef struct {
  double x;
  double y;
  double width;
  double height;
} rio_glyph_box_s;

bool rio_nerd_constrain(uint32_t codepoint, rio_glyph_box_s glyph,
                        double cell_width, double cell_height,
                        double icon_height_single, uint8_t constraint_width,
                        rio_glyph_box_s *out);
rio_selection_s rio_render_state_selection(const rio_render_state_t *state);

/* Bumped when a change breaks hosts built against an earlier header;
 * additions keep it. */
#define RIO_ABI_VERSION 1u
/* RIO_ABI_VERSION of the built library. */
uint32_t rio_abi_version(void);

/* The features the library was built with, as RIO_FEATURE_* bits. */
#define RIO_FEATURE_PTY (1u << 0)
#define RIO_FEATURE_GRAPHICS (1u << 1)
#define RIO_FEATURE_NERD_FONT (1u << 2)
uint32_t rio_features(void);

/* Copy the calling thread's last error message (UTF-8, NUL-terminated,
 * cut at a character boundary) into buf; returns the full length without
 * the NUL, 0 when none. A NULL buf or a cap of 0 copies nothing. Set by
 * rio_engine_new / rio_surface_new failures, by rio_surface_search on a
 * bad pattern, and by any caught panic; cleared by the next successful
 * rio_engine_new or rio_surface_new. */
size_t rio_last_error(char *buf, size_t cap);

#define RIO_CELL_WIDTH_NARROW 0u
/* First cell of a double-width char. */
#define RIO_CELL_WIDTH_WIDE 1u
/* Second cell of a double-width char: draw nothing, WIDE covers it. */
#define RIO_CELL_WIDTH_SPACER 2u
/* Last column, left blank when a wide char wrapped to the next row. */
#define RIO_CELL_WIDTH_LEADING_SPACER 3u

/* The row continues on the next one (soft wrap); set on its last cell. */
#define RIO_CELL_FLAG_WRAPLINE (1u << 0)
/* Attached cluster codepoints: see rio_render_state_cell_cluster. */
#define RIO_CELL_FLAG_CLUSTER (1u << 1)
/* An SGR 58 underline color, in `underline`. */
#define RIO_CELL_FLAG_UNDERLINE_COLOR (1u << 2)
/* An OSC 8 link: see rio_render_state_link_at. */
#define RIO_CELL_FLAG_HYPERLINK (1u << 3)

typedef struct {
  /* Never 0: blank cells read as ' '. */
  uint32_t codepoint;
  rio_color_s fg;
  rio_color_s bg;
  /* Kind RIO_COLOR_NONE without SGR 58. */
  rio_color_s underline;
  /* RIO_STYLE_* bits only (0-12). */
  uint16_t style_flags;
  /* RIO_CELL_WIDTH_* */
  uint8_t width;
  /* RIO_CELL_FLAG_* */
  uint8_t flags;
} rio_row_cell_s;

/* Copy one snapshot row into out[0..min(columns, cap)). Returns the row's
 * column count (call again with a bigger buffer when it exceeds cap); 0 for
 * a NULL state or a line out of range. Same colors as rio_render_state_cell. */
size_t rio_render_state_row_cells(const rio_render_state_t *state, uint16_t line,
                                  rio_row_cell_s *out, size_t cap);

/* Milliseconds until an active synchronized update (mode 2026) expires,
 * rounded up; -1 when none is active. A host without a PTY schedules one
 * rio_render_state_update at that time so a held frame is released. */
int64_t rio_surface_sync_remaining_ms(const rio_surface_t *surface);

/* Lines held in scrollback; search lines count from its top. */
size_t rio_surface_history_size(const rio_surface_t *surface);
/* Whole buffer as a VT stream (SGR + OSC 8) that rebuilds it when injected
 * into a surface of the same width. Free with rio_text_free. */
char *rio_surface_serialize(const rio_surface_t *surface);

typedef struct {
  uint32_t start_line;
  uint16_t start_col;
  uint32_t end_line;
  uint16_t end_col;
} rio_match_s;

/* Regex (Rio's regex-automata syntax) over scrollback + screen, top to
 * bottom; lines counted from the top of scrollback; end inclusive.
 * Writes up to cap matches and returns how many were found (stops at max).
 * Returns -1 for an invalid pattern (message via rio_last_error), and for
 * a NULL surface or pattern. */
int64_t rio_surface_search(const rio_surface_t *surface, const char *pattern,
                           size_t pattern_len, size_t max, rio_match_s *out,
                           size_t cap);

/* OSC 8 URI of a snapshot cell, NULL when none; free with rio_text_free. */
char *rio_render_state_link_at(const rio_render_state_t *state, uint16_t line,
                               uint16_t column);

#ifdef __cplusplus
}
#endif

#endif
