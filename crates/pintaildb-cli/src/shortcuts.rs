// Ported from cpp-baseline/tools/shell/linenoise/linenoise.cpp (GetShellShortcuts) @ rust-port-baseline
//
//! The keyboard shortcuts of the line editor: the table `.help shortcuts` prints, and the
//! rustyline bindings that make the keys do what it says. Keep the two in step.

use rustyline::{
    CharSearch, Cmd, ConditionalEventHandler, Event, EventContext, EventHandler, KeyCode, KeyEvent, Modifiers,
    Movement, RepeatCount,
};

/// `ShortcutEntry`.
pub struct ShortcutEntry {
    pub key_name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

const fn entry(key_name: &'static str, description: &'static str, category: &'static str) -> ShortcutEntry {
    ShortcutEntry {
        key_name,
        description,
        category,
    }
}

/// `GetShellShortcuts`. Ctrl+Q then click (move the cursor to a mouse click) is left out:
/// rustyline reads no mouse events.
pub const SHELL_SHORTCUTS: &[ShortcutEntry] = &[
    // Control
    entry(
        "Enter / Ctrl+J / Ctrl+G",
        "Submit input, or add a line to an unfinished statement",
        "Control",
    ),
    entry("Ctrl+C", "Cancel current input or interrupt in-flight query", "Control"),
    entry("Ctrl+D", "Exit shell (when line is empty)", "Control"),
    entry("Ctrl+L", "Clear screen", "Control"),
    entry("Ctrl+Z", "Suspend shell", "Control"),
    entry("Tab", "Auto-complete", "Control"),
    // Editing
    entry(
        "Ctrl+D / Delete",
        "Delete character under cursor (or exit if line is empty)",
        "Editing",
    ),
    entry("Ctrl+H / Backspace", "Delete character before cursor", "Editing"),
    entry("Ctrl+K", "Delete from cursor to end of line", "Editing"),
    entry("Ctrl+U", "Delete entire line", "Editing"),
    entry("Ctrl+W", "Delete previous word", "Editing"),
    entry("Alt+D", "Delete next word", "Editing"),
    entry("Alt+Backspace", "Delete previous word", "Editing"),
    entry("Ctrl+T", "Swap character under cursor with previous", "Editing"),
    entry("Alt+T", "Swap current word with previous", "Editing"),
    entry("Alt+C", "Capitalize next word", "Editing"),
    entry("Alt+L", "Lowercase next word", "Editing"),
    entry("Alt+U", "Uppercase next word", "Editing"),
    entry("Alt+R", "Delete entire line", "Editing"),
    entry("Alt+\\", "Remove spaces around cursor", "Editing"),
    entry("Ctrl+X", "Insert newline (also in a finished statement)", "Editing"),
    // Navigation
    entry("Ctrl+A / Home", "Go to beginning of line", "Navigation"),
    entry("Ctrl+E / End", "Go to end of line", "Navigation"),
    entry("Ctrl+B / Left", "Move cursor left", "Navigation"),
    entry("Ctrl+F / Right", "Move cursor right", "Navigation"),
    entry("Alt+B / Alt+Left", "Move cursor one word left", "Navigation"),
    entry("Alt+F / Alt+Right", "Move cursor one word right", "Navigation"),
    entry(
        "Up / Down",
        "Move between the lines of a statement, then through the history",
        "Navigation",
    ),
    // History
    entry("Ctrl+P / Up", "Previous history entry", "History"),
    entry("Ctrl+N / Down", "Next history entry", "History"),
    entry("Ctrl+R", "Reverse search history", "History"),
    entry("Ctrl+S", "Forward search history", "History"),
    entry("Ctrl+Up", "Jump to first history entry", "History"),
    entry("Ctrl+Down", "Jump to last history entry", "History"),
    entry(
        "Right / End",
        "Take over the grey suggestion (at the end of the input)",
        "History",
    ),
    entry(
        "Alt+Right / Alt+F",
        "Take over one word of the grey suggestion",
        "History",
    ),
];

/// Binds the keys whose rustyline (emacs mode) default differs from linenoise. The others in
/// [`SHELL_SHORTCUTS`] already do the same thing in rustyline.
pub fn bind_shortcuts<H: rustyline::Helper, I: rustyline::history::History>(editor: &mut rustyline::Editor<H, I>) {
    let bindings = [
        // rustyline: abort; linenoise: submit, like Enter
        (
            KeyEvent::ctrl('G'),
            EventHandler::Simple(Cmd::AcceptOrInsertLine {
                accept_in_the_middle: true,
            }),
        ),
        // rustyline: delete to the start of the line; linenoise: `EditDeleteAll`. Here it is the line with the cursor:
        // Ctrl+C drops the whole statement
        (
            KeyEvent::ctrl('U'),
            EventHandler::Simple(Cmd::Kill(Movement::WholeLine)),
        ),
        (KeyEvent::alt('r'), EventHandler::Simple(Cmd::Kill(Movement::WholeLine))),
        // rustyline: a prefix key (Ctrl+X Ctrl+U undoes); linenoise: insert a newline
        (KeyEvent::ctrl('X'), EventHandler::Simple(Cmd::Newline)),
        (
            KeyEvent(KeyCode::Up, Modifiers::CTRL),
            EventHandler::Simple(Cmd::BeginningOfHistory),
        ),
        (
            KeyEvent(KeyCode::Down, Modifiers::CTRL),
            EventHandler::Simple(Cmd::EndOfHistory),
        ),
        (KeyEvent::alt('\\'), EventHandler::Conditional(Box::new(RemoveSpaces))),
    ];
    for (key, handler) in bindings {
        editor.bind_sequence(key, handler);
    }
}

/// `EditRemoveSpaces` (Alt+\): deletes the spaces around the cursor. A rustyline key runs one
/// command, which edits on one side of the cursor only: with spaces on both sides, it deletes
/// those before the cursor, and a second Alt+\ those after it.
struct RemoveSpaces;

impl ConditionalEventHandler for RemoveSpaces {
    fn handle(&self, _: &Event, _: RepeatCount, _: bool, ctx: &EventContext) -> Option<Cmd> {
        // the movement runs to the nearest other character, not over a count of spaces: rustyline
        // replaces the count of a custom command with the key's repeat count
        let (before, after) = ctx.line().split_at(ctx.pos());
        let kept_before = before.trim_end_matches(' ');
        let kept_after = after.trim_start_matches(' ');
        Some(if kept_before.len() < before.len() {
            Cmd::Kill(match kept_before.chars().next_back() {
                Some(c) => Movement::ViCharSearch(1, CharSearch::BackwardAfter(c)),
                None => Movement::BeginningOfLine,
            })
        } else if kept_after.len() < after.len() {
            Cmd::Kill(match kept_after.chars().next() {
                Some(c) => Movement::ViCharSearch(1, CharSearch::ForwardBefore(c)),
                None => Movement::EndOfLine,
            })
        } else {
            Cmd::Noop
        })
    }
}
