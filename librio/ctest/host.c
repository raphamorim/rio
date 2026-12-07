/* The host-transport gate: a build without the pty feature, where the
 * host carries the bytes. Program output goes in with
 * rio_surface_inject_output, and what the terminal sends back comes out
 * through output_cb. */
#include "../include/librio.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static uint8_t sent[256];
static size_t sent_len = 0;

static void on_wakeup(void *userdata, rio_surface_id_t surface) {
  (void)userdata;
  (void)surface;
}

static void on_output(void *userdata, rio_surface_id_t surface,
                      const uint8_t *bytes, size_t len) {
  (void)userdata;
  (void)surface;
  if (sent_len + len <= sizeof(sent)) {
    memcpy(sent + sent_len, bytes, len);
    sent_len += len;
  }
}

static int failed = 0;

static void check(int ok, const char *what) {
  printf("%s %s\n", ok ? "ok  " : "FAIL", what);
  if (!ok) {
    failed = 1;
  }
}

static void inject(rio_surface_t *surface, const char *bytes) {
  rio_surface_inject_output(surface, bytes, strlen(bytes));
}

int main(void) {
  check(rio_abi_version() == RIO_ABI_VERSION, "abi version matches");
  check(!(rio_features() & RIO_FEATURE_PTY), "built without a pty");
  check(sizeof(rio_row_cell_s) == 32, "rio_row_cell_s is 32 bytes");

  rio_runtime_config_s config = {0};
  config.wakeup_cb = on_wakeup;
  config.output_cb = on_output;
  rio_engine_t *engine = rio_engine_new(&config);
  if (!engine) {
    fprintf(stderr, "engine creation failed\n");
    return 1;
  }

  rio_surface_config_s surface_config = {0};
  surface_config.cols = 20;
  surface_config.rows = 5;
  surface_config.pixel_width = 200;
  surface_config.pixel_height = 100;
  surface_config.scrollback = 100;
  rio_surface_t *surface = rio_surface_new(engine, &surface_config);
  if (!surface) {
    char error[256];
    rio_last_error(error, sizeof(error));
    fprintf(stderr, "surface creation failed: %s\n", error);
    return 1;
  }
  check(rio_surface_child_pid(surface) == 0, "no child");

  /* A cursor position query, split across two calls, is answered
   * through output_cb inside the call that completes it. */
  inject(surface, "hi\x1b[");
  check(sent_len == 0, "a partial query sends nothing");
  inject(surface, "6n");
  check(sent_len == 6 && memcmp(sent, "\x1b[1;3R", 6) == 0,
        "DSR answered through output_cb");

  sent_len = 0;
  rio_surface_text(surface, "ls\r", 3);
  check(sent_len == 3 && memcmp(sent, "ls\r", 3) == 0,
        "typed text goes to output_cb");

  /* Row 1 fills to the last column but one, so the wide char wraps to
   * row 2 and leaves a leading spacer. */
  inject(surface, "\r\n0123456789abcdefghi\xe4\xb8\x80 "
                  "\x1b]8;;https://rio.test\x1b\\link\x1b]8;;\x1b\\");
  rio_render_state_t *state = rio_render_state_new(surface);
  rio_render_state_update(state);

  rio_row_cell_s cells[20];
  size_t columns = rio_render_state_row_cells(state, 0, NULL, 0);
  check(columns == 20, "row_cells reports the column count");
  check(rio_render_state_row_cells(state, 1, cells, 20) == 20, "row 1 read");
  check(cells[0].codepoint == '0' && cells[0].width == RIO_CELL_WIDTH_NARROW,
        "narrow cell");
  check(cells[19].width == RIO_CELL_WIDTH_LEADING_SPACER &&
            (cells[19].flags & RIO_CELL_FLAG_WRAPLINE),
        "leading spacer on a wrapped row");
  rio_render_state_row_cells(state, 2, cells, 20);
  check(cells[0].codepoint == 0x4e00 && cells[0].width == RIO_CELL_WIDTH_WIDE,
        "wide char at the start of the next row");
  check(cells[1].width == RIO_CELL_WIDTH_SPACER, "its spacer");
  check(cells[3].codepoint == 'l' && (cells[3].flags & RIO_CELL_FLAG_HYPERLINK),
        "hyperlink flag");
  char *uri = rio_render_state_link_at(state, 2, 3);
  check(uri && strcmp(uri, "https://rio.test") == 0, "link_at");
  rio_text_free(uri);

  rio_match_s matches[4];
  const char *pattern = "[0-9]+";
  int64_t found =
      rio_surface_search(surface, pattern, strlen(pattern), 10, matches, 4);
  check(found == 1 && matches[0].start_line == 1 &&
            matches[0].start_col == 0 && matches[0].end_col == 9,
        "search");
  check(rio_surface_search(surface, "(", 1, 10, matches, 4) == -1,
        "a bad pattern is -1");
  char error[256];
  size_t error_len = rio_last_error(error, sizeof(error));
  check(error_len > 0 && strncmp(error, "rio_surface_search", 18) == 0,
        "with the reason in rio_last_error");
  printf("     %s\n", error);

  char *stream = rio_surface_serialize(surface);
  check(stream && strstr(stream, "0123456789") &&
            strstr(stream, "\x1b]8;;https://rio.test"),
        "serialize keeps text and links");
  rio_text_free(stream);

  rio_render_state_free(state);
  rio_surface_free(surface);
  rio_engine_free(engine);
  return failed;
}
