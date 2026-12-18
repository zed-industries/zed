//! # Plain Text Output
//!
//! This module provides functionality for rendering plain text output in a terminal-like format.
//! It uses Zed's terminal emulator to process and display text, supporting ANSI escape
//! sequences for formatting, colors, and other terminal features.
//!
//! The main component of this module is the `TerminalOutput` struct, which handles the parsing
//! and rendering of text input, simulating a basic terminal environment within REPL output.
//!
//! This module is used for displaying:
//!
//! - Standard output (stdout)
//! - Standard error (stderr)
//! - Plain text content
//! - Error tracebacks
//!

use gpui::{Bounds, ClipboardItem, Entity, FontStyle, Pixels, TextStyle, WhiteSpace, canvas, size};
use language::Buffer;
use settings::Settings as _;
use terminal::{
    MAX_SCROLL_HISTORY_LINES, Terminal, TerminalBuilder, terminal_settings::TerminalSettings,
};
use terminal_view::terminal_element::{TerminalElement, is_blank};
use theme_settings::ThemeSettings;
use ui::{IntoElement, prelude::*};
use util::{ResultExt as _, paths::PathStyle};

use crate::outputs::OutputContent;
use crate::repl_settings::ReplSettings;

/// Alacritty can't place a wide character, such as `界`, in fewer columns.
const MIN_COLUMNS: usize = 2;

/// The `TerminalOutput` struct handles the parsing and rendering of text input,
/// simulating a basic terminal environment within REPL output.
///
/// `TerminalOutput` is designed to handle various types of text-based output, including:
///
/// * stdout (standard output)
/// * stderr (standard error)
/// * text/plain content
/// * error tracebacks
///
/// It uses Zed's terminal emulator backend to process and render text,
/// supporting ANSI escape sequences for text formatting and colors.
///
pub struct TerminalOutput {
    full_buffer: Option<Entity<Buffer>>,
    /// Keeps the output at `repl.max_columns`, so what's copied and saved doesn't depend on the
    /// width of the pane.
    terminal: Entity<Terminal>,
    /// Draws the output rewrapped from `terminal` to the width it's laid out at.
    display: Entity<Terminal>,
}

/// Returns the default text style for the terminal output.
pub fn text_style(window: &mut Window, cx: &App) -> TextStyle {
    let settings = ThemeSettings::get_global(cx);

    let font_size = settings.buffer_font_size(cx).into();
    let font_family = settings.buffer_font.family.clone();
    let font_features = settings.buffer_font.features.clone();
    let font_weight = settings.buffer_font.weight;
    let font_fallbacks = settings.buffer_font.fallbacks.clone();

    let theme = cx.theme();

    TextStyle {
        font_family,
        font_features,
        font_weight,
        font_fallbacks,
        font_size,
        font_style: FontStyle::Normal,
        line_height: window.line_height().into(),
        background_color: Some(theme.colors().terminal_ansi_background),
        white_space: WhiteSpace::Normal,
        // These are going to be overridden per-cell
        color: theme.colors().terminal_foreground,
        ..Default::default()
    }
}

/// Returns the default terminal size for the terminal output.
pub fn terminal_size(window: &mut Window, cx: &mut App) -> terminal::TerminalBounds {
    let text_style = text_style(window, cx);
    let text_system = window.text_system();

    let line_height = window.line_height();

    let font_pixels = text_style.font_size.to_pixels(window.rem_size());
    let font_id = text_system.resolve_font(&text_style.font());

    let cell_width = text_system
        .advance(font_id, font_pixels, 'w')
        .map(|advance| advance.width)
        .unwrap_or(Pixels::ZERO);

    let num_lines = ReplSettings::get_global(cx).max_lines;
    let columns = ReplSettings::get_global(cx).max_columns.max(MIN_COLUMNS);

    // Reversed math from terminal::TerminalSize to get pixel width according to terminal width
    let width = columns as f32 * cell_width;
    let height = num_lines as f32 * window.line_height();

    terminal::TerminalBounds {
        cell_width,
        line_height,
        bounds: Bounds {
            origin: gpui::Point::default(),
            size: size(width, height),
        },
    }
}

pub fn max_width_for_columns(
    columns: usize,
    window: &mut Window,
    cx: &App,
) -> Option<gpui::Pixels> {
    if columns == 0 {
        return None;
    }

    let text_style = text_style(window, cx);
    let text_system = window.text_system();
    let font_pixels = text_style.font_size.to_pixels(window.rem_size());
    let font_id = text_system.resolve_font(&text_style.font());
    let cell_width = text_system
        .advance(font_id, font_pixels, 'w')
        .map(|advance| advance.width)
        .unwrap_or(Pixels::ZERO);

    Some(cell_width * columns.max(MIN_COLUMNS) as f32)
}

impl TerminalOutput {
    /// Creates a new `TerminalOutput` instance.
    ///
    /// This method initializes a new terminal emulator with default configuration
    /// and sets up the necessary components for handling terminal events and rendering.
    ///
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            terminal: Self::new_terminal(window, cx),
            display: Self::new_terminal(window, cx),
            full_buffer: None,
        }
    }

    fn new_terminal(window: &mut Window, cx: &mut Context<Self>) -> Entity<Terminal> {
        let terminal_bounds = terminal_size(window, cx);
        let background_executor = cx.background_executor().clone();
        let terminal_builder = TerminalBuilder::new_display_only_with_bounds(
            TerminalSettings::get_global(cx).cursor_shape,
            TerminalSettings::get_global(cx).alternate_scroll,
            // Wrapping the output to a narrower pane multiplies its lines, which would otherwise
            // push its start out of the default scrollback. `display` is rebuilt from `terminal`,
            // so both need the larger history.
            Some(MAX_SCROLL_HISTORY_LINES),
            0,
            &background_executor,
            PathStyle::local(),
            terminal_bounds,
        );
        cx.new(|cx| terminal_builder.subscribe(cx))
    }

    /// Creates a new `TerminalOutput` instance with initial content.
    ///
    /// Initializes a new terminal output and populates it with the provided text.
    ///
    /// # Arguments
    ///
    /// * `text` - A string slice containing the initial text for the terminal output.
    /// * `cx` - A mutable reference to the `WindowContext` for initialization.
    ///
    /// # Returns
    ///
    /// A new instance of `TerminalOutput` containing the provided text.
    pub fn from(text: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut output = Self::new(window, cx);
        output.append_text(text, cx);
        output
    }

    /// Appends text to the terminal output.
    ///
    /// Processes each byte of the input text, handling newline characters specially
    /// to ensure proper cursor movement. Uses the ANSI parser to process the input
    /// and update the terminal state.
    ///
    /// As an example, if the user runs the following Python code in this REPL:
    ///
    /// ```python
    /// import time
    /// print("Hello,", end="")
    /// time.sleep(1)
    /// print(" world!")
    /// ```
    ///
    /// Then append_text will be called twice, with the following arguments:
    ///
    /// ```ignore
    /// terminal_output.append_text("Hello,");
    /// terminal_output.append_text(" world!");
    /// ```
    /// Resulting in a single output of "Hello, world!".
    ///
    /// # Arguments
    ///
    /// * `text` - A string slice containing the text to be appended.
    pub fn append_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, cx| {
            terminal.write_output(text.as_bytes(), cx);
        });
        // Where output moves the cursor, like with `\r`, depends on where its lines wrap. So
        // `display` copies the result from `terminal` rather than writing the output itself.
        self.copy_to_display(cx);

        // This will keep the buffer up to date, though with some terminal codes it won't be perfect
        if let Some(buffer) = self.full_buffer.as_ref() {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(buffer.len()..buffer.len(), text)], None, cx);
            });
        }
    }

    pub fn full_text(&self, cx: &App) -> String {
        Self::sanitize_terminal_text(self.terminal.read(cx).get_content())
    }

    /// The number of lines to show, up to the last one with content. Rewriting output that erased
    /// some of it can leave blank lines after it.
    fn line_count(&self, cx: &App) -> usize {
        let display = self.display.read(cx);
        let columns = display.last_content().terminal_bounds.num_columns();
        (0..display.total_lines())
            .rev()
            .find(|&line| {
                display.with_cells_from_line(line, |cells| {
                    cells.take(columns).any(|cell| !is_blank(&cell))
                })
            })
            .map_or(1, |line| line + 1)
    }

    /// Rewraps the displayed output from `terminal`, so resizing back and forth never loses any of
    /// it.
    fn set_display_columns(&mut self, columns: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut display_bounds = terminal_size(window, cx);
        display_bounds.bounds.size.width = display_bounds.cell_width * columns as f32;
        self.display
            .update(cx, |display, _| display.set_size(display_bounds));
        self.copy_to_display(cx);
        cx.notify();
    }

    fn copy_to_display(&self, cx: &mut Context<Self>) {
        let terminal = self.terminal.clone();
        self.display.update(cx, |display, cx| {
            terminal.update(cx, |terminal, _| {
                display.copy_output_from(terminal).log_err()
            });
        });
    }

    fn sanitize_terminal_text(text: String) -> String {
        fn sanitize(mut line: String) -> Option<String> {
            line.retain(|ch| ch != '\u{0}' && ch != '\r');
            if line.trim().is_empty() {
                return None;
            }
            let trimmed = line.trim_end_matches([' ', '\t']);
            Some(trimmed.to_owned())
        }

        let lines = text
            .lines()
            .filter_map(|line| sanitize(line.to_string()))
            .collect::<Vec<_>>();

        if lines.is_empty() {
            String::new()
        } else {
            let mut full_text = lines.join("\n");
            full_text.push('\n');
            full_text
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, point};
    use settings::SettingsStore;
    use std::{cell::Cell, rc::Rc};

    fn init_test(cx: &mut TestAppContext) -> &mut VisualTestContext {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        cx.add_empty_window()
    }

    fn line_height(cx: &mut VisualTestContext) -> Pixels {
        cx.update(|window, cx| text_style(window, cx).line_height_in_pixels(window.rem_size()))
    }

    fn cell_width(cx: &mut VisualTestContext) -> Pixels {
        cx.update(|window, cx| terminal_size(window, cx).cell_width)
    }

    fn columns(output: &Entity<TerminalOutput>, cx: &mut VisualTestContext) -> usize {
        output.read_with(cx, |output, cx| {
            output
                .display
                .read(cx)
                .last_content()
                .terminal_bounds
                .num_columns()
        })
    }

    fn set_max_columns(max_columns: usize, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|settings_store, cx| {
                settings_store
                    .set_user_settings(
                        &format!(r#"{{"repl": {{"max_columns": {max_columns}}}}}"#),
                        cx,
                    )
                    .expect("valid settings");
            });
        });
    }

    /// Draws `output` in `width` and returns how many lines tall it is laid out.
    fn draw_output(
        output: &Entity<TerminalOutput>,
        width: Pixels,
        cx: &mut VisualTestContext,
    ) -> usize {
        let height = Rc::new(Cell::new(Pixels::ZERO));
        // The first frame fits the output to the width, the second lays out the result.
        for _ in 0..2 {
            cx.draw(
                point(px(0.), px(0.)),
                size(width, px(1_000_000.)),
                |_, _| {
                    let height = height.clone();
                    div().relative().child(output.clone()).child(
                        canvas(
                            move |bounds, _, _| height.set(bounds.size.height),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                },
            );
            cx.run_until_parked();
        }
        (height.get() / line_height(cx)).round() as usize
    }

    #[gpui::test]
    fn test_output_includes_lines_scrolled_into_history(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        // More lines than the default scrollback holds.
        let input = (0..11_000)
            .map(|line| format!("line-{line}\n"))
            .collect::<String>();
        let output = cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&input, window, cx)));

        assert_eq!(draw_output(&output, px(2000.), cx), 11_000);
        assert_eq!(
            output.read_with(cx, |output, cx| output.full_text(cx)),
            input
        );
    }

    #[gpui::test]
    fn test_output_wraps_to_available_width(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let line = "x".repeat(200);
        let output = cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&line, window, cx)));
        let cell_width = cell_width(cx);
        let max_columns = cx.update(|_, cx| ReplSettings::get_global(cx).max_columns);
        let max_width = cx
            .update(|window, cx| max_width_for_columns(max_columns, window, cx))
            .expect("max_columns has a width");

        assert_eq!(draw_output(&output, cell_width * 50., cx), 4);
        assert_eq!(columns(&output, cx), 50);

        assert_eq!(draw_output(&output, cell_width * 10., cx), 20);
        assert_eq!(columns(&output, cx), 10);

        assert_eq!(
            draw_output(&output, max_width, cx),
            line.len().div_ceil(max_columns)
        );
        assert_eq!(columns(&output, cx), max_columns);

        draw_output(&output, cell_width * 1000., cx);
        assert_eq!(columns(&output, cx), max_columns);

        assert_eq!(
            output.read_with(cx, |output, cx| output.full_text(cx)),
            format!("{line}\n")
        );
    }

    #[gpui::test]
    fn test_window_relayouts_output_after_fitting_it_to_width(cx: &mut TestAppContext) {
        struct OutputInWidth(Entity<TerminalOutput>, Pixels);

        impl Render for OutputInWidth {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().child(
                    div()
                        .w(self.1)
                        .debug_selector(|| "output".into())
                        .child(self.0.clone()),
                )
            }
        }

        let cell_width = cell_width(init_test(cx));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let output = cx.new(|cx| TerminalOutput::from(&"x".repeat(200), window, cx));
            OutputInWidth(output, cell_width * 50.5)
        });
        cx.run_until_parked();

        let height = cx
            .debug_bounds("output")
            .expect("output is drawn")
            .size
            .height;
        assert_eq!((height / line_height(cx)).round(), 4.);
    }

    #[gpui::test]
    fn test_wide_characters_keep_two_columns(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let input = "界界界\n";
        let existing_output =
            cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(input, window, cx)));
        draw_output(&existing_output, px(800.), cx);

        for max_columns in [0, 1] {
            set_max_columns(max_columns, cx);
            let new_output =
                cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(input, window, cx)));
            for output in [&existing_output, &new_output] {
                draw_output(output, px(800.), cx);
                assert_eq!(columns(output, cx), MIN_COLUMNS);
                assert_eq!(
                    output.read_with(cx, |output, cx| output.full_text(cx)),
                    input
                );

                let notifications = Rc::new(Cell::new(0));
                let _subscription = cx.update(|_, cx| {
                    let notifications = notifications.clone();
                    cx.observe(output, move |_, _| {
                        notifications.set(notifications.get() + 1)
                    })
                });
                draw_output(output, px(800.), cx);
                assert_eq!(notifications.get(), 0, "the output settles at two columns");
            }
        }
    }

    #[gpui::test]
    fn test_narrow_output_keeps_all_lines(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        // Wrapped to ten columns, each line takes 13, more than the default scrollback holds.
        let input = (0..2000)
            .map(|line| format!("{line:04}{}\n", "x".repeat(124)))
            .collect::<String>();
        let output = cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&input, window, cx)));

        assert_eq!(draw_output(&output, cell_width(cx) * 10., cx), 2000 * 13);
    }

    #[gpui::test]
    fn test_resizing_keeps_copied_text(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let cell_width = cell_width(cx);
        // Rewrapped to two columns, these lines overflow the scrollback.
        let long_output = (0..2000)
            .map(|line| format!("{line:04}{}\n", "x".repeat(124)))
            .collect::<String>();
        // Where the tab stops land depends on where the line wraps.
        let tab = format!("{}\tY\n", "x".repeat(49));

        for input in [long_output, tab] {
            let output =
                cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&input, window, cx)));
            let copied_text = output.read_with(cx, |output, cx| output.full_text(cx));
            let line_count = draw_output(&output, px(2000.), cx);

            for width in [px(1.), cell_width * 50., px(2000.)] {
                draw_output(&output, width, cx);
                assert_eq!(
                    output.read_with(cx, |output, cx| output.full_text(cx)),
                    copied_text
                );
            }
            assert_eq!(draw_output(&output, px(2000.), cx), line_count);
        }
    }

    #[gpui::test]
    fn test_appending_to_narrow_output_keeps_wide_characters(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let input = format!("{}界", "x".repeat(49));
        let output = cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&input, window, cx)));
        draw_output(&output, cell_width(cx) * 50., cx);
        output.update(cx, |output, cx| output.append_text("Z", cx));

        assert_eq!(
            displayed_lines(&output, cx),
            ["x".repeat(49), "界Z".to_string()]
        );
        assert_eq!(
            output.read_with(cx, |output, cx| output.full_text(cx)),
            format!("{input}Z\n")
        );
    }

    #[gpui::test]
    fn test_rewriting_narrow_output_replaces_its_lines(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let cell_width = cell_width(cx);
        let output =
            cx.update(|window, cx| cx.new(|cx| TerminalOutput::from("abcdefghijK", window, cx)));
        draw_output(&output, cell_width * 10., cx);
        for _ in 0..100 {
            output.update(cx, |output, cx| output.append_text("\r0123456789L", cx));
        }

        assert_eq!(draw_output(&output, cell_width * 10., cx), 2);
        assert_eq!(displayed_lines(&output, cx), ["0123456789", "L"]);
        assert_eq!(
            output.read_with(cx, |output, cx| output.full_text(cx)),
            "0123456789L\n"
        );
    }

    fn displayed_lines(output: &Entity<TerminalOutput>, cx: &mut VisualTestContext) -> Vec<String> {
        output.read_with(cx, |output, cx| {
            let display = output.display.read(cx);
            let columns = display.last_content().terminal_bounds.num_columns();
            display.with_cells_from_line(0, |cells| {
                cells
                    .map(|cell| (!cell.is_wide_char_spacer()).then(|| cell.character()))
                    .collect::<Vec<_>>()
                    .chunks(columns)
                    .map(|line| {
                        line.iter()
                            .flatten()
                            .collect::<String>()
                            .trim_end()
                            .to_string()
                    })
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
            })
        })
    }

    #[gpui::test]
    fn test_output_paints_lines_in_view(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let input = (0..100)
            .map(|line| {
                if line % 2 == 0 {
                    "\x1b[41m even \x1b[0m\n"
                } else {
                    "\x1b[42m odd \x1b[0m\n"
                }
            })
            .collect::<String>();
        let output = cx.update(|window, cx| cx.new(|cx| TerminalOutput::from(&input, window, cx)));
        let line_height = line_height(cx);
        let first_line_in_view = 61;
        let lines_in_view = 4;

        for _ in 0..2 {
            cx.draw(
                point(px(0.), px(0.)),
                size(px(800.), line_height * lines_in_view as f32),
                |_, _| {
                    div().size_full().overflow_hidden().child(
                        div()
                            .relative()
                            .top(-line_height * first_line_in_view as f32)
                            .child(output.clone()),
                    )
                },
            );
            cx.run_until_parked();
        }

        let (painted_lines, red, green) = cx.update(|window, cx| {
            let scale_factor = window.scale_factor();
            let painted_lines = window
                .painted_quads()
                .into_iter()
                .filter_map(|quad| {
                    let line = (quad.bounds.origin.y.0 / scale_factor / f32::from(line_height))
                        .round() as usize;
                    Some((line, quad.background.as_solid()?))
                })
                .collect::<Vec<_>>();
            let colors = cx.theme().colors();
            (
                painted_lines,
                colors.terminal_ansi_red,
                colors.terminal_ansi_green,
            )
        });

        assert_eq!(
            painted_lines,
            (0..lines_in_view)
                .map(|line| {
                    let color = if (first_line_in_view + line) % 2 == 0 {
                        red
                    } else {
                        green
                    };
                    (line, color)
                })
                .collect::<Vec<_>>()
        );
    }

    #[gpui::test]
    fn test_max_width_for_columns_zero(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let result = cx.update(|window, cx| max_width_for_columns(0, window, cx));
        assert!(result.is_none());
    }

    #[gpui::test]
    fn test_max_width_for_one_column_fits_two(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let result = cx.update(|window, cx| max_width_for_columns(1, window, cx));
        assert_eq!(result, Some(cell_width(cx) * MIN_COLUMNS as f32));
    }

    #[gpui::test]
    fn test_max_width_for_columns_matches_cell_width(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let columns = 5;
        let (result, expected) = cx.update(|window, cx| {
            let text_style = text_style(window, cx);
            let text_system = window.text_system();
            let font_pixels = text_style.font_size.to_pixels(window.rem_size());
            let font_id = text_system.resolve_font(&text_style.font());
            let cell_width = text_system
                .advance(font_id, font_pixels, 'w')
                .map(|advance| advance.width)
                .unwrap_or(gpui::Pixels::ZERO);
            let result = max_width_for_columns(columns, window, cx);
            (result, cell_width * columns as f32)
        });

        let Some(result) = result else {
            panic!("expected max width for columns {columns}");
        };
        let result_f32: f32 = result.into();
        let expected_f32: f32 = expected.into();
        assert!((result_f32 - expected_f32).abs() < 0.01);
    }

    #[gpui::test]
    fn test_append_text_preserves_split_ansi_sequence(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let text = cx.update(|window, cx| {
            let output = cx.new(|cx| TerminalOutput::new(window, cx));
            output.update(cx, |output, cx| {
                output.append_text("\x1b[", cx);
                output.append_text("31mred\x1b[0m", cx);
                output.full_text(cx)
            })
        });

        assert_eq!(text, "red\n");
    }

    #[gpui::test]
    fn test_full_text_reads_terminal_output(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        cx.update(|window, cx| {
            let output = cx.new(|cx| TerminalOutput::new(window, cx));
            output.update(cx, |output, cx| {
                output.append_text("hello\n", cx);
                assert_eq!(output.full_text(cx), "hello\n");
            });
        });
    }

    #[gpui::test]
    fn test_initial_text_uses_repl_terminal_size(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let (text, expected) = cx.update(|window, cx| {
            let columns = ReplSettings::get_global(cx).max_columns;
            let input = format!("\x1b[{columns}Gx");
            let output = cx.new(|cx| TerminalOutput::from(&input, window, cx));
            (
                output.read(cx).full_text(cx),
                format!("{}x\n", " ".repeat(columns - 1)),
            )
        });

        assert_eq!(text, expected);
    }

    #[gpui::test]
    fn test_repl_history_ignores_terminal_scrollback_setting(cx: &mut TestAppContext) {
        let cx = init_test(cx);
        let (text, expected) = cx.update(|window, cx| {
            cx.update_global::<SettingsStore, _>(|settings_store, cx| {
                settings_store.update_user_settings(cx, |settings| {
                    settings
                        .terminal
                        .get_or_insert_default()
                        .max_scroll_history_lines = Some(0);
                });
            });

            let input = (0..40)
                .map(|line| format!("line-{line}\n"))
                .collect::<String>();
            let output = cx.new(|cx| TerminalOutput::from(&input, window, cx));
            (output.read(cx).full_text(cx), input)
        });

        assert_eq!(text, expected);
    }
}

impl Render for TerminalOutput {
    /// Renders the terminal output as a GPUI element.
    ///
    /// Converts the current terminal state into a renderable GPUI element. It handles
    /// the layout of the terminal grid, calculates the dimensions of the output, and
    /// creates a canvas element that paints the terminal cells and background rectangles.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let display = self.display.clone();
        let output = cx.entity();

        let text_style = text_style(window, cx);
        let minimum_contrast = TerminalSettings::get_global(cx).minimum_contrast;
        let max_columns = ReplSettings::get_global(cx).max_columns;

        let text_line_height = text_style.line_height_in_pixels(window.rem_size());
        let height = self.line_count(cx) as f32 * text_line_height;

        let text_system = window.text_system();
        let font_pixels = text_style.font_size.to_pixels(window.rem_size());
        let font_id = text_system.resolve_font(&text_style.font());

        let cell_width = text_system
            .advance(font_id, font_pixels, 'w')
            .map(|advance| advance.width)
            .unwrap_or(Pixels::ZERO);

        canvas(
            // prepaint
            move |bounds, window, cx| {
                // Layout snaps to device pixels, so an output sized to a whole number of columns
                // can measure slightly narrower than that.
                let width = bounds.size.width + px(1.) / window.scale_factor();
                let columns = ((width / cell_width) as usize)
                    .min(max_columns)
                    .max(MIN_COLUMNS);
                let display_columns = display
                    .read(cx)
                    .last_content()
                    .terminal_bounds
                    .num_columns();
                if display_columns != columns {
                    window.defer(cx, move |window, cx| {
                        output.update(cx, |output, cx| {
                            output.set_display_columns(columns, window, cx)
                        });
                    });
                }

                let visible_bounds = window.content_mask().bounds.intersect(&bounds);
                if visible_bounds.size.height <= Pixels::ZERO
                    || visible_bounds.size.width <= Pixels::ZERO
                {
                    return Default::default();
                }
                let first_visible_line =
                    ((visible_bounds.top() - bounds.top()) / text_line_height) as usize;
                let visible_line_count =
                    (visible_bounds.size.height / text_line_height).ceil() as usize + 1;
                display
                    .read(cx)
                    .with_cells_from_line(first_visible_line, |cells| {
                        TerminalElement::layout_grid(
                            cells.take(visible_line_count * display_columns),
                            first_visible_line as i32,
                            &text_style,
                            None,
                            minimum_contrast,
                            cx,
                        )
                    })
            },
            // paint
            move |bounds, (rects, batched_text_runs, block_element_rects), window, cx| {
                for rect in rects {
                    rect.paint(
                        bounds.origin,
                        &terminal::TerminalBounds {
                            cell_width,
                            line_height: text_line_height,
                            bounds,
                        },
                        window,
                    );
                }

                for batch in batched_text_runs {
                    batch.paint(
                        bounds.origin,
                        &terminal::TerminalBounds {
                            cell_width,
                            line_height: text_line_height,
                            bounds,
                        },
                        window,
                        cx,
                    );
                }

                for block_element_rect in block_element_rects {
                    block_element_rect.paint(
                        bounds.origin,
                        &terminal::TerminalBounds {
                            cell_width,
                            line_height: text_line_height,
                            bounds,
                        },
                        window,
                    );
                }
            },
        )
        .w_full()
        // We must set the height explicitly for the editor block to size itself correctly
        .h(height)
        .into_any_element()
    }
}

impl OutputContent for TerminalOutput {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.full_text(_cx)))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        if self.full_buffer.as_ref().is_some() {
            return self.full_buffer.clone();
        }

        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(self.full_text(cx), cx)
                .with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });

        self.full_buffer = Some(buffer.clone());
        Some(buffer)
    }
}
