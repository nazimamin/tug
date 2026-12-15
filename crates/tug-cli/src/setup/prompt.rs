//! Inline interactive prompt widgets for `tug setup`.
//!
//! Uses raw-mode `crossterm` inline redraws on real terminals (`Context::is_live_tty`),
//! collapsing each answered prompt into one clean summary line in scrollback.
//! Falls back to numbered line prompts on synthetic test contexts so setup flows
//! can be exercised deterministically without a PTY.

use std::io::{self, Write};

use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::queue;
use crossterm::style::{Attribute, Color, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{
    Clear, ClearType, disable_raw_mode, enable_raw_mode, size as terminal_size,
};
use tug_protocol::Text;

use crate::execute::Context;
use crate::out::Line;

/// One selectable option in [`select`] or [`multi_select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) label: String,
    pub(crate) detail: Option<String>,
}

impl Choice {
    pub(crate) fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            detail: None,
        }
    }

    pub(crate) fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Outcome of an interactive prompt.
#[derive(Debug)]
pub(crate) enum PromptError {
    /// User pressed Esc, Ctrl-C, or reached EOF.
    Cancelled,
    /// Underlying terminal I/O failed.
    Io(io::Error),
}

impl From<io::Error> for PromptError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step<T> {
    Continue,
    Done(T),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavKey {
    Up,
    Down,
    ToggleSide,
    Space,
    Enter,
    Char(char),
    Cancel,
    Other,
}

fn classify_key(key: KeyEvent) -> NavKey {
    if is_cancel(key) {
        return NavKey::Cancel;
    }
    match key.code {
        KeyCode::Up => NavKey::Up,
        KeyCode::Down => NavKey::Down,
        KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => NavKey::ToggleSide,
        KeyCode::Enter => NavKey::Enter,
        KeyCode::Char(' ') => NavKey::Space,
        KeyCode::Char(ch) => NavKey::Char(ch),
        KeyCode::Esc => NavKey::Cancel,
        KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Insert
        | KeyCode::F(_)
        | KeyCode::Null
        | KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => NavKey::Other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectState {
    len: usize,
    cursor: usize,
}

impl SelectState {
    fn new(len: usize, default: usize) -> Self {
        Self {
            len,
            cursor: default.min(len.saturating_sub(1)),
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<usize> {
        match classify_key(key) {
            NavKey::Cancel => return Step::Cancelled,
            NavKey::Up | NavKey::Char('k') => self.cursor = wrap_prev(self.cursor, self.len),
            NavKey::Down | NavKey::Char('j') => self.cursor = wrap_next(self.cursor, self.len),
            NavKey::Enter => return Step::Done(self.cursor),
            NavKey::ToggleSide | NavKey::Space | NavKey::Char(_) | NavKey::Other => {}
        }
        Step::Continue
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MultiSelectState {
    checked: Vec<bool>,
    cursor: usize,
}

impl MultiSelectState {
    fn new(checked: Vec<bool>) -> Self {
        Self { checked, cursor: 0 }
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<Vec<bool>> {
        let len = self.checked.len();
        match classify_key(key) {
            NavKey::Cancel => return Step::Cancelled,
            NavKey::Up | NavKey::Char('k') => self.cursor = wrap_prev(self.cursor, len),
            NavKey::Down | NavKey::Char('j') => self.cursor = wrap_next(self.cursor, len),
            NavKey::Space => {
                if let Some(slot) = self.checked.get_mut(self.cursor) {
                    *slot = !*slot;
                }
            }
            NavKey::Char('a') => {
                let target = !self.checked.iter().all(|v| *v);
                self.checked.fill(target);
            }
            NavKey::Enter => return Step::Done(self.checked.clone()),
            NavKey::ToggleSide | NavKey::Char(_) | NavKey::Other => {}
        }
        Step::Continue
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfirmState {
    value: bool,
}

impl ConfirmState {
    fn new(default: bool) -> Self {
        Self { value: default }
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<bool> {
        match classify_key(key) {
            NavKey::Cancel => return Step::Cancelled,
            NavKey::Char('y' | 'Y') => return Step::Done(true),
            NavKey::Char('n' | 'N') => return Step::Done(false),
            NavKey::ToggleSide | NavKey::Char('h' | 'l') => self.value = !self.value,
            NavKey::Enter => return Step::Done(self.value),
            NavKey::Up | NavKey::Down | NavKey::Space | NavKey::Char(_) | NavKey::Other => {}
        }
        Step::Continue
    }
}

fn is_cancel(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc)
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        || (key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL))
}

fn wrap_prev(cursor: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if cursor == 0 { len - 1 } else { cursor - 1 }
}

fn wrap_next(cursor: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (cursor + 1) % len
}

/// Restores raw mode and cursor visibility when dropped.
struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stderr = io::stderr();
        if let Err(err) = queue!(stderr, Hide).and_then(|()| stderr.flush()) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut stderr = io::stderr();
        let _ = queue!(stderr, Show, ResetColor).and_then(|()| stderr.flush());
        let _ = disable_raw_mode();
    }
}

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Renders one inline spinner frame on stderr for live TTYs.
pub(crate) fn spin_frame(frame: usize, message: &str, context: &Context) {
    if !context.is_live_tty() {
        return;
    }
    let glyph = SPINNER_FRAMES[frame % SPINNER_FRAMES.len()];
    let safe = Text::new(message);
    let line = clip_line(&format!("{glyph} {}", safe.as_str()), max_line_width());
    let mut stderr = io::stderr();
    let _ = queue!(
        stderr,
        MoveToColumn(0),
        Clear(ClearType::CurrentLine),
        SetForegroundColor(Color::Cyan)
    );
    let _ = write!(stderr, "{line}");
    let _ = queue!(stderr, ResetColor);
    let _ = stderr.flush();
}

/// Clears any active spinner line on live TTYs.
pub(crate) fn spin_clear(context: &Context) {
    if !context.is_live_tty() {
        return;
    }
    let mut stderr = io::stderr();
    let _ = queue!(stderr, MoveToColumn(0), Clear(ClearType::CurrentLine));
    let _ = stderr.flush();
}

/// Replaces the inline spinner line with a final status line.
pub(crate) fn spin_finish(ok: bool, message: &str, context: &mut Context) {
    if context.is_live_tty() {
        let mut stderr = io::stderr();
        let _ = queue!(stderr, MoveToColumn(0), Clear(ClearType::CurrentLine));
        let color = if ok { Color::Green } else { Color::Yellow };
        let mark = if ok { "✓ " } else { "! " };
        let _ = queue!(stderr, SetForegroundColor(color));
        let _ = write!(stderr, "{mark}");
        let _ = queue!(stderr, ResetColor);
        let _ = writeln!(stderr, "{}", Text::new(message).as_str());
        let _ = stderr.flush();
    } else {
        context.say(&Line::new().text(&Text::new(message)));
    }
}

/// Single-choice prompt returning the selected index.
pub(crate) fn select(
    title: &str,
    items: &[Choice],
    default: usize,
    context: &mut Context,
) -> Result<usize, PromptError> {
    if items.is_empty() {
        return Err(PromptError::Cancelled);
    }
    if context.is_live_tty() {
        select_tty(title, items, default)
    } else {
        select_line(title, items, default, context)
    }
}

/// Multi-choice checkbox prompt returning one boolean per item.
pub(crate) fn multi_select(
    title: &str,
    items: &[Choice],
    defaults: &[bool],
    context: &mut Context,
) -> Result<Vec<bool>, PromptError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let initial: Vec<bool> = (0..items.len())
        .map(|i| defaults.get(i).copied().unwrap_or(false))
        .collect();
    if context.is_live_tty() {
        multi_select_tty(title, items, initial)
    } else {
        multi_select_line(title, items, initial, context)
    }
}

/// Yes/no confirmation prompt.
pub(crate) fn confirm(
    title: &str,
    default: bool,
    context: &mut Context,
) -> Result<bool, PromptError> {
    if context.is_live_tty() {
        confirm_tty(title, default)
    } else {
        confirm_line(title, default, context)
    }
}

fn select_tty(title: &str, items: &[Choice], default: usize) -> Result<usize, PromptError> {
    let mut state = SelectState::new(items.len(), default);
    let mut drawn = 0_u16;
    let choice = {
        let _guard = RawModeGuard::enter()?;
        loop {
            drawn = draw_select(title, items, state.cursor, drawn)?;
            let Some(key) = read_key()? else {
                continue;
            };
            match state.on_key(key) {
                Step::Continue => {}
                Step::Done(idx) => {
                    clear_block(drawn)?;
                    break idx;
                }
                Step::Cancelled => {
                    clear_block(drawn)?;
                    return Err(PromptError::Cancelled);
                }
            }
        }
    };
    let chosen = items.get(choice).map_or("", |c| c.label.as_str());
    print_done_tty(title, chosen);
    Ok(choice)
}

fn multi_select_tty(
    title: &str,
    items: &[Choice],
    initial: Vec<bool>,
) -> Result<Vec<bool>, PromptError> {
    let mut state = MultiSelectState::new(initial);
    let mut drawn = 0_u16;
    let selected = {
        let _guard = RawModeGuard::enter()?;
        loop {
            drawn = draw_multi(title, items, &state, drawn)?;
            let Some(key) = read_key()? else {
                continue;
            };
            match state.on_key(key) {
                Step::Continue => {}
                Step::Done(checked) => {
                    clear_block(drawn)?;
                    break checked;
                }
                Step::Cancelled => {
                    clear_block(drawn)?;
                    return Err(PromptError::Cancelled);
                }
            }
        }
    };
    let summary = summarize_selected(items, &selected);
    print_done_tty(title, &summary);
    Ok(selected)
}

fn confirm_tty(title: &str, default: bool) -> Result<bool, PromptError> {
    let mut state = ConfirmState::new(default);
    let mut drawn = 0_u16;
    let answer = {
        let _guard = RawModeGuard::enter()?;
        loop {
            drawn = draw_confirm(title, state.value, drawn)?;
            let Some(key) = read_key()? else {
                continue;
            };
            match state.on_key(key) {
                Step::Continue => {}
                Step::Done(val) => {
                    clear_block(drawn)?;
                    break val;
                }
                Step::Cancelled => {
                    clear_block(drawn)?;
                    return Err(PromptError::Cancelled);
                }
            }
        }
    };
    print_done_tty(title, if answer { "yes" } else { "no" });
    Ok(answer)
}

fn read_key() -> io::Result<Option<KeyEvent>> {
    if let Event::Key(key) = event::read()?
        && key.kind != KeyEventKind::Release
    {
        return Ok(Some(key));
    }
    Ok(None)
}

fn clear_block(drawn: u16) -> io::Result<()> {
    let mut stderr = io::stderr();
    if drawn > 0 {
        queue!(stderr, MoveUp(drawn), MoveToColumn(0))?;
    }
    queue!(stderr, Clear(ClearType::FromCursorDown))?;
    stderr.flush()
}

fn draw_select(title: &str, items: &[Choice], cursor: usize, prev: u16) -> io::Result<u16> {
    let mut stderr = io::stderr();
    rewind(&mut stderr, prev)?;
    let width = max_line_width();
    write_header(&mut stderr, title, "↑/↓ move · Enter select", width)?;
    for (idx, item) in items.iter().enumerate() {
        let active = idx == cursor;
        let prefix = if active { "  > " } else { "    " };
        write_item(&mut stderr, prefix, item, active, width)?;
    }
    stderr.flush()?;
    Ok(u16::try_from(items.len().saturating_add(1)).unwrap_or(u16::MAX))
}

fn draw_multi(
    title: &str,
    items: &[Choice],
    state: &MultiSelectState,
    prev: u16,
) -> io::Result<u16> {
    let mut stderr = io::stderr();
    rewind(&mut stderr, prev)?;
    let width = max_line_width();
    write_header(&mut stderr, title, "Space toggle · Enter confirm", width)?;
    for (idx, item) in items.iter().enumerate() {
        let active = idx == state.cursor;
        let checked = state.checked.get(idx).copied().unwrap_or(false);
        let prefix = match (active, checked) {
            (true, true) => "  > [x] ",
            (true, false) => "  > [ ] ",
            (false, true) => "    [x] ",
            (false, false) => "    [ ] ",
        };
        write_item(&mut stderr, prefix, item, active, width)?;
    }
    stderr.flush()?;
    Ok(u16::try_from(items.len().saturating_add(1)).unwrap_or(u16::MAX))
}

fn draw_confirm(title: &str, value: bool, prev: u16) -> io::Result<u16> {
    let mut stderr = io::stderr();
    rewind(&mut stderr, prev)?;
    let width = max_line_width();
    let choices = if value { "[Yes] / no" } else { "yes / [No]" };
    let safe_title = Text::new(title);
    let line = clip_line(&format!("? {}  {}", safe_title.as_str(), choices), width);
    queue!(
        stderr,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan)
    )?;
    write!(stderr, "{line}")?;
    queue!(stderr, ResetColor, SetAttribute(Attribute::Reset))?;
    write!(stderr, "\r\n")?;
    stderr.flush()?;
    Ok(1)
}

fn rewind(stderr: &mut io::Stderr, prev: u16) -> io::Result<()> {
    if prev > 0 {
        queue!(stderr, MoveUp(prev), MoveToColumn(0))?;
    }
    queue!(stderr, Clear(ClearType::FromCursorDown))
}

fn write_header(stderr: &mut io::Stderr, title: &str, hint: &str, width: usize) -> io::Result<()> {
    let safe = Text::new(title);
    let head = clip_line(&format!("? {}  ({hint})", safe.as_str()), width);
    queue!(
        stderr,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan)
    )?;
    write!(stderr, "{head}")?;
    queue!(stderr, ResetColor, SetAttribute(Attribute::Reset))?;
    write!(stderr, "\r\n")
}

fn write_item(
    stderr: &mut io::Stderr,
    prefix: &str,
    item: &Choice,
    active: bool,
    width: usize,
) -> io::Result<()> {
    let label = Text::new(&item.label);
    let text = match &item.detail {
        Some(detail) => format!(
            "{prefix}{} — {}",
            label.as_str(),
            Text::new(detail).as_str()
        ),
        None => format!("{prefix}{}", label.as_str()),
    };
    let clipped = clip_line(&text, width);
    if active {
        queue!(
            stderr,
            SetAttribute(Attribute::Bold),
            SetForegroundColor(Color::Cyan)
        )?;
        write!(stderr, "{clipped}")?;
        queue!(stderr, ResetColor, SetAttribute(Attribute::Reset))?;
    } else {
        write!(stderr, "{clipped}")?;
    }
    write!(stderr, "\r\n")
}

fn print_done_tty(title: &str, summary: &str) {
    let mut stderr = io::stderr();
    let _ = queue!(stderr, SetForegroundColor(Color::Green));
    let _ = write!(stderr, "✓ ");
    let _ = queue!(stderr, ResetColor, SetAttribute(Attribute::Bold));
    let _ = write!(stderr, "{}", Text::new(title).as_str());
    let _ = queue!(stderr, SetAttribute(Attribute::Reset));
    let _ = writeln!(stderr, ": {}", Text::new(summary).as_str());
    let _ = stderr.flush();
}

fn max_line_width() -> usize {
    terminal_size()
        .map(|(cols, _)| usize::from(cols).saturating_sub(2).max(20))
        .unwrap_or(78)
}

fn clip_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count >= max_chars {
            out.pop();
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn summarize_selected(items: &[Choice], checked: &[bool]) -> String {
    let names: Vec<&str> = items
        .iter()
        .zip(checked)
        .filter_map(|(item, on)| on.then_some(item.label.as_str()))
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

fn select_line(
    title: &str,
    items: &[Choice],
    default: usize,
    context: &mut Context,
) -> Result<usize, PromptError> {
    let default = default.min(items.len().saturating_sub(1));
    context.say(&Line::new().text(&Text::new(title)));
    for (idx, item) in items.iter().enumerate() {
        let mut line = Line::of("  ")
            .shown(idx + 1)
            .word(". ")
            .text(&Text::new(&item.label));
        if let Some(detail) = &item.detail {
            line = line.word(" — ").text(&Text::new(detail));
        }
        context.say(&line);
    }
    loop {
        context.prompt(&Line::of("Choice [").shown(default + 1).word("]: "));
        let Some(raw) = context.read_input_line()? else {
            return Err(PromptError::Cancelled);
        };
        match parse_select_answer(&raw, items.len(), default) {
            Some(Ok(idx)) => return Ok(idx),
            Some(Err(())) => return Err(PromptError::Cancelled),
            None => context.say(&Line::of("Enter a number from the list, or q to cancel.")),
        }
    }
}

fn multi_select_line(
    title: &str,
    items: &[Choice],
    defaults: Vec<bool>,
    context: &mut Context,
) -> Result<Vec<bool>, PromptError> {
    context.say(&Line::new().text(&Text::new(title)));
    for (idx, item) in items.iter().enumerate() {
        let mark = if defaults.get(idx).copied().unwrap_or(false) {
            "[x]"
        } else {
            "[ ]"
        };
        let mut line = Line::of("  ")
            .shown(idx + 1)
            .word(". ")
            .word(mark)
            .word(" ")
            .text(&Text::new(&item.label));
        if let Some(detail) = &item.detail {
            line = line.word(" — ").text(&Text::new(detail));
        }
        context.say(&line);
    }
    loop {
        context.prompt(&Line::of(
            "Select numbers (e.g. 1,2), 'none', or Enter to keep defaults: ",
        ));
        let Some(raw) = context.read_input_line()? else {
            return Err(PromptError::Cancelled);
        };
        match parse_multi_answer(&raw, &defaults) {
            Some(Ok(chosen)) => return Ok(chosen),
            Some(Err(())) => return Err(PromptError::Cancelled),
            None => context.say(&Line::of(
                "Enter comma-separated numbers, 'none', or press Enter for defaults.",
            )),
        }
    }
}

fn confirm_line(title: &str, default: bool, context: &mut Context) -> Result<bool, PromptError> {
    let hint = if default { " [Y/n]: " } else { " [y/N]: " };
    loop {
        context.prompt(&Line::new().text(&Text::new(title)).word(hint));
        let Some(raw) = context.read_input_line()? else {
            return Err(PromptError::Cancelled);
        };
        match parse_confirm_answer(&raw, default) {
            Some(Ok(val)) => return Ok(val),
            Some(Err(())) => return Err(PromptError::Cancelled),
            None => context.say(&Line::of("Enter y or n (or q to cancel).")),
        }
    }
}

fn parse_select_answer(raw: &str, len: usize, default: usize) -> Option<Result<usize, ()>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(Ok(default));
    }
    if trimmed.eq_ignore_ascii_case("q") {
        return Some(Err(()));
    }
    let num: usize = trimmed.parse().ok()?;
    (1..=len).contains(&num).then_some(Ok(num - 1))
}

fn parse_multi_answer(raw: &str, defaults: &[bool]) -> Option<Result<Vec<bool>, ()>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(Ok(defaults.to_vec()));
    }
    if trimmed.eq_ignore_ascii_case("q") {
        return Some(Err(()));
    }
    if trimmed.eq_ignore_ascii_case("none") || trimmed == "0" {
        return Some(Ok(vec![false; defaults.len()]));
    }
    let mut chosen = vec![false; defaults.len()];
    for token in trimmed.split([',', ' ']).filter(|s| !s.is_empty()) {
        let num: usize = token.parse().ok()?;
        let slot = chosen.get_mut(num.checked_sub(1)?)?;
        *slot = true;
    }
    Some(Ok(chosen))
}

fn parse_confirm_answer(raw: &str, default: bool) -> Option<Result<bool, ()>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(Ok(default));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Ok(true)),
        "n" | "no" => Some(Ok(false)),
        "q" => Some(Err(())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn select_state_wraps_and_cancels() {
        let mut s = SelectState::new(3, 0);
        assert_eq!(s.on_key(key(KeyCode::Up)), Step::Continue);
        assert_eq!(s.cursor, 2);
        assert_eq!(s.on_key(key(KeyCode::Down)), Step::Continue);
        assert_eq!(s.cursor, 0);
        assert_eq!(s.on_key(key(KeyCode::Char('j'))), Step::Continue);
        assert_eq!(s.on_key(key(KeyCode::Enter)), Step::Done(1));
        assert_eq!(
            s.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Step::Cancelled
        );
    }

    #[test]
    fn multi_select_state_toggles_single_and_all() {
        let mut m = MultiSelectState::new(vec![true, false, false]);
        assert_eq!(m.on_key(key(KeyCode::Down)), Step::Continue);
        assert_eq!(m.on_key(key(KeyCode::Char(' '))), Step::Continue);
        assert_eq!(m.checked, vec![true, true, false]);
        assert_eq!(m.on_key(key(KeyCode::Char('a'))), Step::Continue);
        assert_eq!(m.checked, vec![true, true, true]);
        assert_eq!(m.on_key(key(KeyCode::Char('a'))), Step::Continue);
        assert_eq!(m.checked, vec![false, false, false]);
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            Step::Done(vec![false, false, false])
        );
        assert_eq!(m.on_key(key(KeyCode::Esc)), Step::Cancelled);
    }

    #[test]
    fn confirm_state_toggles_and_submits() {
        let mut c = ConfirmState::new(true);
        assert_eq!(c.on_key(key(KeyCode::Right)), Step::Continue);
        assert_eq!(c.on_key(key(KeyCode::Enter)), Step::Done(false));
        assert_eq!(c.on_key(key(KeyCode::Char('y'))), Step::Done(true));
    }

    #[test]
    fn line_parsers_handle_defaults_and_cancel() {
        assert_eq!(parse_select_answer("", 3, 1), Some(Ok(1)));
        assert_eq!(parse_select_answer("3", 3, 0), Some(Ok(2)));
        assert_eq!(parse_select_answer("4", 3, 0), None);
        assert_eq!(parse_select_answer("q", 3, 0), Some(Err(())));

        assert_eq!(
            parse_multi_answer("", &[true, false]),
            Some(Ok(vec![true, false]))
        );
        assert_eq!(
            parse_multi_answer("none", &[true, true]),
            Some(Ok(vec![false, false]))
        );
        assert_eq!(
            parse_multi_answer("2", &[true, false]),
            Some(Ok(vec![false, true]))
        );
        assert_eq!(parse_confirm_answer("", true), Some(Ok(true)));
        assert_eq!(parse_confirm_answer("n", true), Some(Ok(false)));
    }
}
