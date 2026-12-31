//! The prompt (`Prompt` of `shell_prompt.cpp`): a text with parts in brackets, such as `{setting:current_database}`, that
//! are filled in each time it is shown.

use crate::Shell;
use crate::highlight::{HighlightElementType, PrintColor, PrintIntensity, terminal_code};
use pintaildb_common::render_width::render_width;

/// The prompt until `.prompt` sets another: `shop D `, and `shop* D ` in a transaction.
pub const DEFAULT_PROMPT: &str = "{max_length:50}{highlight_element:prompt}{setting:current_database_and_schema}\
     {setting:transaction}{color:reset} D ";
const DEFAULT_CONTINUATION: &str = "‣ ";

const SETTINGS: [&str; 4] = [
    "current_database",
    "current_schema",
    "current_database_and_schema",
    "transaction",
];
/// What a text too long ends with.
const CUT: &str = "... D ";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    Setting(String),
    Sql(String),
    /// codes that color what follows
    Style(PrintColor, PrintIntensity),
    Element(HighlightElementType),
    Reset,
}

/// A parsed prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// as it was given
    pub template: String,
    pub continuation: String,
    parts: Vec<Part>,
    max_length: Option<usize>,
}

impl Default for Prompt {
    fn default() -> Self {
        Self::parse(DEFAULT_PROMPT).unwrap_or_else(|_| Self {
            template: "D ".into(),
            continuation: DEFAULT_CONTINUATION.into(),
            parts: vec![Part::Text("D ".into())],
            max_length: None,
        })
    }
}

/// `Prompt::AddComponent`.
fn part(name: &str, value: &str) -> Result<Part, String> {
    let known = ["setting", "sql", "color", "highlight_element"];
    if !known.contains(&name) {
        return Err(format!("Invalid Input Error: Unknown bracket type {name}"));
    }
    if value.is_empty() {
        return Err(format!("Invalid Input Error: {name} requires a parameter"));
    }
    let invalid = |message: String| format!("Invalid Input Error: {}", message.trim_end());
    Ok(match (name, value) {
        ("setting", _) if SETTINGS.contains(&value) => Part::Setting(value.into()),
        ("setting", _) => {
            return Err(format!(
                "Invalid Input Error: unsupported setting \"{value}\" for setting, supported values: {}",
                SETTINGS.join(", ")
            ));
        }
        ("sql", _) => Part::Sql(value.into()),
        ("color", "bold") => Part::Style(PrintColor::Standard, PrintIntensity::Bold),
        ("color", "underline") => Part::Style(PrintColor::Standard, PrintIntensity::Underline),
        ("color", "reset") => Part::Reset,
        ("color", _) => Part::Style(PrintColor::from_name(value).map_err(invalid)?, PrintIntensity::Standard),
        _ => Part::Element(HighlightElementType::from_name(value).map_err(invalid)?),
    })
}

/// The text to show and the same with colors.
#[derive(Default)]
struct Shown {
    plain: String,
    styled: String,
    /// nothing fits any more
    full: bool,
}

impl Shown {
    /// `Prompt::HandleText`.
    fn add(&mut self, text: &str, max_length: Option<usize>) {
        if self.full {
            return;
        }
        // a file's name can have control characters, which would act on the terminal
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        let Some(max) = max_length else {
            self.push(&text);
            return;
        };
        if render_width(&self.plain) + render_width(&text) <= max {
            self.push(&text);
            return;
        }
        let room = max.saturating_sub(CUT.len());
        for c in text.chars() {
            let mut next = self.plain.clone();
            next.push(c);
            if render_width(&next) > room {
                break;
            }
            self.push(c.encode_utf8(&mut [0; 4]));
        }
        self.push(CUT);
        self.full = true;
    }

    fn push(&mut self, text: &str) {
        self.plain.push_str(text);
        self.styled.push_str(text);
    }
}

impl Prompt {
    /// `Prompt::ParsePrompt`.
    pub fn parse(template: &str) -> Result<Self, String> {
        let mut parts = Vec::new();
        let mut max_length = None;
        let mut text = String::new();
        // in a bracket: its name, once the colon after it was read
        let mut bracket: Option<Option<String>> = None;
        let mut characters = template.chars();
        let unterminated =
            || format!("Invalid Input Error: Failed to parse prompt \"{template}\" - unterminated bracket or escape");
        while let Some(c) = characters.next() {
            match (c, &mut bracket) {
                ('\\', _) => text.push(characters.next().ok_or_else(unterminated)?),
                ('{', None) => {
                    if !text.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut text)));
                    }
                    bracket = Some(None);
                }
                (':', Some(name @ None)) => *name = Some(std::mem::take(&mut text)),
                ('}', Some(name)) => {
                    let last = std::mem::take(&mut text);
                    let (name, value) = match name.take() {
                        Some(name) => (name, last),
                        None => (last, String::new()),
                    };
                    bracket = None;
                    if name == "max_length" {
                        let length = value.parse().map_err(|_| {
                            "Invalid Input Error: max_length requires a parameter that is a number".to_string()
                        })?;
                        max_length = Some(length);
                    } else {
                        parts.push(part(&name, &value)?);
                    }
                }
                _ => text.push(c),
            }
        }
        if bracket.is_some() {
            return Err(unterminated());
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        Ok(Self {
            template: template.into(),
            continuation: DEFAULT_CONTINUATION.into(),
            parts,
            max_length,
        })
    }

    /// `Prompt::GeneratePrompt`: the text, and the same with colors.
    pub fn show(&self, shell: &Shell) -> (String, String) {
        let mut shown = Shown::default();
        let colored = shell.highlighter.is_enabled();
        for part in &self.parts {
            let code = match part {
                Part::Text(text) => {
                    shown.add(text, self.max_length);
                    continue;
                }
                Part::Setting(name) => {
                    shown.add(&setting(shell, name), self.max_length);
                    continue;
                }
                Part::Sql(sql) => {
                    shown.add(&value_of(shell, sql), self.max_length);
                    continue;
                }
                Part::Style(color, intensity) => terminal_code(*color, *intensity),
                Part::Element(element) => {
                    let (color, intensity) = shell.highlighter.element(*element);
                    terminal_code(color, intensity)
                }
                Part::Reset => "\x1b[00m".to_string(),
            };
            if colored {
                shown.styled.push_str(&code);
            }
        }
        if colored {
            // what is typed has its own colors
            shown.styled.push_str("\x1b[00m");
        }
        (shown.plain, shown.styled)
    }
}

/// `Prompt::HandleSetting`.
fn setting(shell: &Shell, name: &str) -> String {
    let Some(conn) = &shell.conn else {
        return String::new();
    };
    if name == "transaction" {
        return match conn.open_transaction() {
            None => "",
            Some(transaction) if transaction.aborted => "!",
            Some(_) => "*",
        }
        .into();
    }
    let (database, schema) = conn.current_names();
    match name {
        "current_database" => database,
        "current_schema" => schema,
        _ if schema == "main" => database,
        _ => format!("{database}.{schema}"),
    }
}

/// `Prompt::ExecuteSQL`: the single value of `sql`. It runs on a connection of its own: an error in it must not end the
/// transaction of the user.
fn value_of(shell: &Shell, sql: &str) -> String {
    let Some(Ok(mut conn)) = shell.db.as_ref().map(pintaildb::Database::connect) else {
        return "#ERROR".into();
    };
    // Ctrl+C ends a slow one
    shell.interrupts.begin_line();
    let result = shell
        .interrupts
        .statement()
        .and_then(|handle| conn.with_interrupt(&handle, |conn| conn.query(sql)));
    shell.interrupts.end_line();
    let Ok(result) = result else {
        return "#ERROR".into();
    };
    match (result.column_count(), result.row_count()) {
        (_, 0) => "#EMPTY#".into(),
        (1, 1) => {
            let value = result.value(0, 0);
            if value.is_null() {
                "#NULL#".into()
            } else {
                value.try_to_string().unwrap_or_else(|_| "#ERROR".into())
            }
        }
        (1, _) => "#MULTIPLE_ROWS#".into(),
        _ => "#MULTIPLE_COLUMNS#".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(template: &str) -> String {
        Prompt::parse(template).unwrap_err()
    }

    #[test]
    fn brackets_and_escapes_are_parsed() {
        let prompt =
            Prompt::parse("a\\{b{max_length:9}{setting:transaction}{color:reset}{sql:SELECT '\\}:'} > ").unwrap();
        assert_eq!(
            prompt.parts,
            [
                Part::Text("a{b".into()),
                Part::Setting("transaction".into()),
                Part::Reset,
                Part::Sql("SELECT '}:'".into()),
                Part::Text(" > ".into()),
            ]
        );
        assert_eq!(prompt.max_length, Some(9));
        assert_eq!(Prompt::default().template, DEFAULT_PROMPT);
    }

    #[test]
    fn wrong_prompts_are_refused() {
        assert!(error("{").contains("unterminated bracket"));
        assert!(error("\\").contains("unterminated"));
        assert!(error("{yyy}").contains("yyy"));
        assert!(error("{sql}").contains("sql requires a parameter"));
        assert!(error("{color:xxx}").contains("xxx"));
        assert!(error("{setting:xxx}").contains("current_database, current_schema"));
        assert!(error("{max_length:x}").contains("max_length"));
    }

    #[test]
    fn a_long_text_is_cut() {
        let mut shown = Shown::default();
        shown.add("0123456789abcdef", Some(12));
        shown.add(" D ", Some(12));
        assert_eq!(shown.plain, "012345... D ");
        let mut shown = Shown::default();
        shown.add("数据库数据库数据库", Some(12));
        assert_eq!(shown.plain, "数据库... D ");
        let mut shown = Shown::default();
        shown.add("shop", Some(12));
        shown.add(" D ", Some(12));
        assert_eq!(shown.plain, "shop D ");
    }

    #[test]
    fn control_characters_are_left_out() {
        let mut shown = Shown::default();
        shown.add("a\u{1b}[2Jb\n", None);
        assert_eq!(shown.plain, "a[2Jb");
    }
}
