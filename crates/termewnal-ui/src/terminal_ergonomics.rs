//! Terminal ergonomics UI state and overlays: `Ctrl+F` search bar, multi-line paste guard,
//! drag-and-drop routing, and OS clipboard/URL helpers.

use std::path::{Path, PathBuf};

use iced::widget::{Id, button, column, container, opaque, row, scrollable, space, text, text_input, tooltip};
use iced::{Alignment, Color, Element, Length, Padding, Theme};
use termewnal_core::{CursorStyle, RgbColor, ThemePalette};
use termewnal_pty::{
    CursorShape, GridSearchMatch, PtySession, SearchOptions, TerminalBuffer, shell_escape_path,
};

use crate::app::{Message, SessionId};
use crate::ui_theme::{
    ChromePalette, PillTone, chrome_tooltip, hairline_h, inset_well_style, modal_card_style,
    modal_overlay, modal_width, mono_font, pill_button_style, status_dot, styled_input_style,
    tabby_scrollable_style,
};

/// Returns the widget `Id` for the `Ctrl+F` scrollback search input.
pub fn search_input_id() -> Id {
    Id::new("termewnal-scrollback-search-input")
}

/// Converts a persisted [`CursorStyle`] into `alacritty_terminal`'s [`CursorShape`].
pub const fn cursor_style_to_shape(style: CursorStyle) -> CursorShape {
    match style {
        CursorStyle::Block => CursorShape::Block,
        CursorStyle::Underline => CursorShape::Underline,
        CursorStyle::Beam => CursorShape::Beam,
    }
}

/// Converts a core [`RgbColor`] into an [`iced::Color`].
pub const fn rgb_to_iced(c: RgbColor) -> Color {
    Color::from_rgb8(c.r, c.g, c.b)
}

/// Converts a built-in theme name to the closest matching [`iced::Theme`].
pub fn iced_theme_from_name(name: &str) -> Theme {
    iced_theme_with_overrides(name, &termewnal_core::ThemeOverrides::default())
}

/// Resolves an `iced::Theme` applying optional custom color overrides from `config.toml`.
pub fn iced_theme_with_overrides(
    name: &str,
    overrides: &termewnal_core::ThemeOverrides,
) -> Theme {
    if !overrides.is_empty() {
        let pal = termewnal_core::ThemePalette::for_name_with_overrides(name, overrides);
        return Theme::custom(
            pal.theme.name().to_string(),
            iced::theme::Palette {
                background: rgb_to_iced(pal.background),
                text: rgb_to_iced(pal.foreground),
                primary: rgb_to_iced(pal.ui_accent),
                success: rgb_to_iced(pal.ansi[2]),
                warning: rgb_to_iced(pal.ansi[3]),
                danger: rgb_to_iced(pal.ansi[1]),
            },
        );
    }
    let builtin = termewnal_core::BuiltinTheme::resolve(name);
    match builtin {
        termewnal_core::BuiltinTheme::Catppuccin => Theme::CatppuccinMocha,
        termewnal_core::BuiltinTheme::CatppuccinLatte => Theme::CatppuccinLatte,
        termewnal_core::BuiltinTheme::TokyoNight => Theme::TokyoNight,
        termewnal_core::BuiltinTheme::TokyoNightLight => Theme::TokyoNightLight,
        termewnal_core::BuiltinTheme::Dracula => Theme::Dracula,
        termewnal_core::BuiltinTheme::Nord => Theme::Nord,
        termewnal_core::BuiltinTheme::Dark => Theme::Dark,
        termewnal_core::BuiltinTheme::Light => Theme::Light,
        termewnal_core::BuiltinTheme::SolarizedDark => Theme::SolarizedDark,
        termewnal_core::BuiltinTheme::SolarizedLight => Theme::SolarizedLight,
        termewnal_core::BuiltinTheme::GruvboxDark => Theme::GruvboxDark,
        termewnal_core::BuiltinTheme::GruvboxLight => Theme::GruvboxLight,
        termewnal_core::BuiltinTheme::Kanagawa => Theme::KanagawaWave,
        other => {
            let pal = other.palette();
            Theme::custom(
                other.name(),
                iced::theme::Palette {
                    background: rgb_to_iced(pal.background),
                    text: rgb_to_iced(pal.foreground),
                    primary: rgb_to_iced(pal.ui_accent),
                    success: rgb_to_iced(pal.ansi[2]),
                    warning: rgb_to_iced(pal.ansi[3]),
                    danger: rgb_to_iced(pal.ansi[1]),
                },
            )
        }
    }
}

/// Opens a URL or file path using the OS default handler without blocking the UI thread.
pub fn open_url_with_system(url: &str) -> Result<(), String> {
    open::that_detached(url).map_err(|err| format!("failed to open '{url}': {err}"))
}

/// Fallback clipboard read via `arboard` (including Wayland `wayland-data-control`).
pub fn read_clipboard_via_arboard() -> Option<String> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    clipboard.get_text().ok().filter(|s| !s.is_empty())
}

/// Returns `true` when pasting `text` would transmit at least one newline/carriage return.
pub fn is_multiline_paste(text: &str) -> bool {
    text.contains('\n') || text.contains('\r')
}

/// Formats clipboard text for terminal PTY insertion, honoring bracketed paste mode when enabled.
pub fn format_paste_bytes(text: &str, bracketed_paste: bool) -> Vec<u8> {
    if bracketed_paste {
        let sanitized = text
            .replace("\x1b[201~", "")
            .replace("\x1b[200~", "")
            .replace("\r\n", "\n");
        let mut out = String::with_capacity(sanitized.len() + 12);
        out.push_str("\x1b[200~");
        out.push_str(&sanitized);
        out.push_str("\x1b[201~");
        out.into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Pending multi-line paste awaiting user confirmation before dispatch to a `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPaste {
    pub session_id: SessionId,
    pub text: String,
    pub line_count: usize,
}

impl PendingPaste {
    /// Creates a [`PendingPaste`] prompt descriptor from `text`.
    pub fn new(session_id: SessionId, text: String) -> Self {
        let normalized = text.replace("\r\n", "\n");
        let line_count = normalized.split(['\n', '\r']).count().max(2);
        Self {
            session_id,
            text,
            line_count,
        }
    }

    /// Produces a bounded preview snippet suitable for displaying inside the confirmation dialog.
    pub fn preview(&self) -> String {
        const MAX_LINES: usize = 6;
        const MAX_CHARS: usize = 320;

        let mut preview = String::new();
        for (idx, line) in self.text.lines().take(MAX_LINES).enumerate() {
            if idx > 0 {
                preview.push('\n');
            }
            preview.push_str(line);
            if preview.chars().count() >= MAX_CHARS {
                break;
            }
        }
        let truncated: String = preview.chars().take(MAX_CHARS).collect();
        if self.text.chars().count() > truncated.chars().count() {
            format!("{truncated}...")
        } else {
            truncated
        }
    }
}

/// Routed outcome when a desktop file is dropped onto the Termewnal window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDropAction {
    /// Insert a POSIX shell-escaped path into the target terminal `Session`.
    InsertShellPath {
        session_id: SessionId,
        escaped_text: String,
    },
    /// Enqueue an SFTP upload `Transfer` when dropped onto the SFTP drawer or `Shift`-dropped on SSH.
    UploadToSftp {
        session_id: SessionId,
        path: PathBuf,
    },
}

/// Classifies a file-drop event cleanly so Ticket 13's SFTP drawer can hook `Shift`-drops.
pub fn classify_file_drop(
    session_id: SessionId,
    path: &Path,
    is_ssh_session: bool,
    shift_held: bool,
    over_sftp_drawer: bool,
) -> FileDropAction {
    if is_ssh_session && (over_sftp_drawer || shift_held) {
        FileDropAction::UploadToSftp {
            session_id,
            path: path.to_path_buf(),
        }
    } else {
        FileDropAction::InsertShellPath {
            session_id,
            escaped_text: format!("{} ", shell_escape_path(path)),
        }
    }
}

/// Interactive `Ctrl+F` scrollback search bar state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchBarState {
    pub open: bool,
    pub input_focused: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub regex_error: Option<String>,
    pub matches: Vec<GridSearchMatch>,
    pub active_index: Option<usize>,
}

impl SearchBarState {
    /// Opens the search bar and refreshes matches against `session` if a query is already present.
    pub fn open(&mut self, session: Option<&PtySession>) -> Option<GridSearchMatch> {
        self.open_buffer(session.map(|pty| pty.buffer().as_ref()))
    }

    /// Opens the search bar against a shared [`TerminalBuffer`] (local or SSH `Session`).
    pub fn open_buffer(&mut self, buffer: Option<&TerminalBuffer>) -> Option<GridSearchMatch> {
        self.open = true;
        self.input_focused = true;
        self.refresh_matches_buffer(buffer, true)
    }

    /// Closes the search bar and clears active match highlights.
    pub fn close(&mut self) {
        self.open = false;
        self.input_focused = false;
        self.regex_error = None;
        self.matches.clear();
        self.active_index = None;
    }

    /// Updates the incremental search `query` and returns the newly selected match, if any.
    pub fn set_query(
        &mut self,
        query: String,
        session: Option<&PtySession>,
    ) -> Option<GridSearchMatch> {
        self.set_query_buffer(query, session.map(|pty| pty.buffer().as_ref()))
    }

    /// Updates the incremental search `query` against a [`TerminalBuffer`].
    pub fn set_query_buffer(
        &mut self,
        query: String,
        buffer: Option<&TerminalBuffer>,
    ) -> Option<GridSearchMatch> {
        self.query = query;
        self.refresh_matches_buffer(buffer, true)
    }

    /// Toggles case-sensitive matching (`Aa`) and refreshes search matches.
    pub fn toggle_case_sensitive(&mut self, buffer: Option<&TerminalBuffer>) -> Option<GridSearchMatch> {
        self.case_sensitive = !self.case_sensitive;
        self.refresh_matches_buffer(buffer, true)
    }

    /// Toggles regular-expression matching (`.*`) and refreshes search matches.
    pub fn toggle_regex(&mut self, buffer: Option<&TerminalBuffer>) -> Option<GridSearchMatch> {
        self.use_regex = !self.use_regex;
        self.refresh_matches_buffer(buffer, true)
    }

    /// Re-evaluates search matches against `session` (e.g. when new PTY output arrives).
    pub fn refresh_matches(
        &mut self,
        session: Option<&PtySession>,
        reset_to_first: bool,
    ) -> Option<GridSearchMatch> {
        self.refresh_matches_buffer(session.map(|pty| pty.buffer().as_ref()), reset_to_first)
    }

    /// Re-evaluates search matches against a [`TerminalBuffer`].
    pub fn refresh_matches_buffer(
        &mut self,
        buffer: Option<&TerminalBuffer>,
        reset_to_first: bool,
    ) -> Option<GridSearchMatch> {
        if !self.open || self.query.is_empty() {
            self.regex_error = None;
            self.matches.clear();
            self.active_index = None;
            return None;
        }

        let opts = SearchOptions {
            case_sensitive: self.case_sensitive,
            use_regex: self.use_regex,
        };
        let search_res = match buffer {
            Some(buf) => buf.search_scrollback_with_options(&self.query, opts),
            None => Ok(Vec::new()),
        };
        match search_res {
            Ok(matches) => {
                self.regex_error = None;
                self.matches = matches;
            }
            Err(err) => {
                self.regex_error = Some(err);
                self.matches.clear();
                self.active_index = None;
                return None;
            }
        }

        if self.matches.is_empty() {
            self.active_index = None;
            None
        } else {
            let idx = if reset_to_first {
                0
            } else {
                self.active_index
                    .map(|prev| prev.min(self.matches.len() - 1))
                    .unwrap_or(0)
            };
            self.active_index = Some(idx);
            self.matches.get(idx).copied()
        }
    }

    /// Advances to the next match (wrapping to `0`), returning the selected match.
    pub fn step_next(&mut self) -> Option<GridSearchMatch> {
        if self.matches.is_empty() {
            self.active_index = None;
            return None;
        }
        let next = match self.active_index {
            Some(idx) => (idx + 1) % self.matches.len(),
            None => 0,
        };
        self.active_index = Some(next);
        self.matches.get(next).copied()
    }

    /// Moves to the previous match (wrapping to the last match), returning the selected match.
    pub fn step_prev(&mut self) -> Option<GridSearchMatch> {
        if self.matches.is_empty() {
            self.active_index = None;
            return None;
        }
        let prev = match self.active_index {
            Some(0) | None => self.matches.len() - 1,
            Some(idx) => idx - 1,
        };
        self.active_index = Some(prev);
        self.matches.get(prev).copied()
    }

    /// Returns the active match if one is selected.
    pub fn active_match(&self) -> Option<GridSearchMatch> {
        self.active_index
            .and_then(|idx| self.matches.get(idx).copied())
    }

    /// Formats a concise match counter label (e.g. `"1 / 4"`, `"Invalid regex"`, or `"No matches"`).
    pub fn status_label(&self) -> String {
        if self.query.is_empty() {
            String::new()
        } else if self.regex_error.is_some() {
            "Invalid regex".to_string()
        } else if let Some(idx) = self.active_index {
            format!("{} / {}", idx + 1, self.matches.len())
        } else {
            "No matches".to_string()
        }
    }
}

/// Renders the floating top-right `Ctrl+F` search bar overlay.
pub fn search_bar_view<'a>(
    state: &SearchBarState,
    palette: &ThemePalette,
) -> Element<'a, Message, Theme, iced::Renderer> {
    search_bar_view_responsive(state, palette, 1280.0)
}

/// Renders the floating top-right `Ctrl+F` search panel modeled after Tabby's `search-panel`.
pub fn search_bar_view_responsive<'a>(
    state: &SearchBarState,
    palette: &ThemePalette,
    available_width: f32,
) -> Element<'a, Message, Theme, iced::Renderer> {
    search_bar_view_responsive_with_offset(state, palette, available_width, 0.0)
}

/// Renders the floating `Ctrl+F` search panel with an explicit `top_offset` so it clears the top header.
pub fn search_bar_view_responsive_with_offset<'a>(
    state: &SearchBarState,
    palette: &ThemePalette,
    available_width: f32,
    top_offset: f32,
) -> Element<'a, Message, Theme, iced::Renderer> {
    let chrome = ChromePalette::from_palette(palette);
    let card_max_w = (available_width - 28.0).clamp(260.0, 480.0);

    let input = text_input("Search", &state.query)
        .id(search_input_id())
        .on_input(Message::SearchQueryChanged)
        .on_submit(Message::SearchSubmit)
        .size(13)
        .padding([6, 10])
        .style(styled_input_style(chrome))
        .width(Length::Fill);

    let counter_color = if state.regex_error.is_some() {
        chrome.danger
    } else {
        chrome.text_muted
    };
    let counter = text(state.status_label())
        .size(11)
        .color(counter_color);

    let case_btn = chrome_tooltip(
        button(text("Aa").size(11))
            .padding([5, 6])
            .style(pill_button_style(
                chrome,
                if state.case_sensitive {
                    PillTone::ActiveAccent
                } else {
                    PillTone::Ghost
                },
            ))
            .on_press(Message::SearchToggleCaseSensitive),
        "Match case",
        tooltip::Position::Bottom,
        chrome,
    );

    let regex_btn = chrome_tooltip(
        button(text(".*").size(11).font(mono_font()))
            .padding([5, 6])
            .style(pill_button_style(
                chrome,
                if state.use_regex {
                    PillTone::ActiveAccent
                } else {
                    PillTone::Ghost
                },
            ))
            .on_press(Message::SearchToggleRegex),
        "Use regular expression",
        tooltip::Position::Bottom,
        chrome,
    );

    let prev_btn = chrome_tooltip(
        button(text("▲").size(11))
            .padding([5, 7])
            .style(pill_button_style(chrome, PillTone::Ghost))
            .on_press(Message::SearchPrev),
        "Previous match (Shift+Enter)",
        tooltip::Position::Bottom,
        chrome,
    );

    let next_btn = chrome_tooltip(
        button(text("▼").size(11))
            .padding([5, 7])
            .style(pill_button_style(chrome, PillTone::Ghost))
            .on_press(Message::SearchNext),
        "Next match (Enter)",
        tooltip::Position::Bottom,
        chrome,
    );

    let close_btn = chrome_tooltip(
        button(text("×").size(14))
            .padding([3, 8])
            .style(pill_button_style(chrome, PillTone::Ghost))
            .on_press(Message::CloseSearch),
        "Close (Esc)",
        tooltip::Position::Bottom,
        chrome,
    );

    let bar_row = row![
        input,
        case_btn,
        regex_btn,
        counter,
        prev_btn,
        next_btn,
        close_btn,
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    let mut card_col = column![bar_row].spacing(4);
    let has_regex_error = state.regex_error.is_some();
    if let Some(err) = &state.regex_error {
        card_col = card_col.push(text(err.clone()).size(11).color(chrome.danger));
    }

    let card = container(card_col)
        .width(Length::Fixed(card_max_w))
        .padding(Padding::from([4, 8]))
        .style(move |_theme| iced::widget::container::Style {
            background: Some(iced::Background::Color(chrome.bg_more)),
            border: iced::Border {
                color: if has_regex_error {
                    chrome.danger
                } else {
                    chrome.border_subtle
                },
                width: 1.0,
                radius: iced::border::Radius::from(if top_offset > 0.0 { 5.0 } else { 0.0 }),
            },
            text_color: Some(chrome.text_primary),
            ..Default::default()
        });

    container(opaque(card))
        .width(Length::Fill)
        .padding(Padding {
            top: top_offset,
            right: 16.0,
            bottom: 0.0,
            left: 12.0,
        })
        .align_x(iced::alignment::Horizontal::Right)
        .align_y(iced::alignment::Vertical::Top)
        .into()
}

/// Renders the multi-line paste confirmation modal overlay.
pub fn paste_confirm_modal_view<'a>(
    pending: &PendingPaste,
    palette: &ThemePalette,
) -> Element<'a, Message, Theme, iced::Renderer> {
    paste_confirm_modal_view_responsive(pending, palette, 1280.0)
}

/// Renders the multi-line paste confirmation modal clamped to `window_width`.
pub fn paste_confirm_modal_view_responsive<'a>(
    pending: &PendingPaste,
    palette: &ThemePalette,
    window_width: f32,
) -> Element<'a, Message, Theme, iced::Renderer> {
    let chrome = ChromePalette::from_palette(palette);
    let card_w = modal_width(480.0, window_width);
    let char_count = pending.text.chars().count();

    let heading = row![
        status_dot(chrome.warning),
        text(format!(
            "Paste {} lines ({char_count} chars) into terminal?",
            pending.line_count
        ))
        .size(15)
        .color(chrome.text_primary),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let hint = text("Multi-line text may execute commands immediately.")
        .size(12)
        .color(chrome.text_muted);

    let preview_scroll = scrollable(
        text(pending.preview())
            .size(12)
            .font(mono_font())
            .color(chrome.text_secondary),
    )
    .height(Length::Shrink)
    .style(tabby_scrollable_style(chrome));

    let preview_box = container(preview_scroll)
        .width(Length::Fill)
        .max_height(200.0)
        .padding([8, 10])
        .style(move |_theme| inset_well_style(chrome));

    let actions = row![
        space::horizontal(),
        button(text("Cancel").size(12))
            .padding([6, 12])
            .style(pill_button_style(chrome, PillTone::Subtle))
            .on_press(Message::CancelPendingPaste),
        button(text("Paste").size(12))
            .padding([6, 14])
            .style(pill_button_style(chrome, PillTone::Primary))
            .on_press(Message::ConfirmPendingPaste),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let card = container(
        column![heading, hint, preview_box, hairline_h(chrome), actions].spacing(10),
    )
    .width(Length::Fixed(card_w))
    .padding(16)
    .style(move |_theme| modal_card_style(chrome, true));

    modal_overlay(card.into(), Some(Message::CancelPendingPaste), 24.0)
}
