// Ported from cpp-baseline/tools/shell/shell.cpp @ rust-port-baseline
//
//! The pintaildb shell: the C++ baseline's command-line interface over the pintail engine.

mod box_renderer;
mod commands;
mod completion;
mod context_completion;
mod edit;
mod file_columns;
mod functions;
mod highlight;
mod hints;
mod interrupt;
mod multiline;
mod pager;
mod prompt;
mod ranking;
mod renderers;
mod saved;
mod secrets;
mod shortcuts;
mod startup;
mod statement_log;
mod status;
mod table_metadata;
mod table_name;
mod words;

use pintaildb::{Connection, Database, Error, QueryResult};

/// Small blocks are cached per thread, large ones mappings of their own ([`pintaildb_common::alloc`]).
#[global_allocator]
static GLOBAL: pintaildb_common::alloc::PintailAllocator = pintaildb_common::alloc::PintailAllocator;
use pintaildb_core::execution::gpu_scan;
use pintaildb_parser::ast::Statement;
use rustyline::history::History as _;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `RenderMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    Line,
    Column,
    List,
    Semi,
    Html,
    Tcl,
    Csv,
    Explain,
    Ascii,
    Pretty,
    Box,
    Latex,
    Trash,
    Json,
    Markdown,
    Table,
    DuckBox,
    JsonLines,
    Insert,
    Quote,
}

impl RenderMode {
    /// `ModeToString`.
    pub fn name(self) -> &'static str {
        match self {
            RenderMode::Line => "line",
            RenderMode::Column => "column",
            RenderMode::List => "list",
            RenderMode::Semi => "semi",
            RenderMode::Html => "html",
            RenderMode::Tcl => "tcl",
            RenderMode::Csv => "csv",
            RenderMode::Explain => "explain",
            RenderMode::Ascii => "ascii",
            RenderMode::Pretty => "prettyprint",
            RenderMode::Box => "box",
            RenderMode::Latex => "latex",
            RenderMode::Trash => "trash",
            RenderMode::Json => "json",
            RenderMode::Markdown => "markdown",
            RenderMode::Table => "table",
            RenderMode::DuckBox => "duckbox",
            RenderMode::JsonLines => "jsonlines",
            RenderMode::Insert => "insert",
            RenderMode::Quote => "quote",
        }
    }
}

/// `BailOnError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bail {
    Automatic,
    Bail,
    DontBail,
}

/// `InputMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Standard,
    File,
    PintaildbRc,
}

/// What a dot command returns (`MetadataResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandResult {
    Success,
    Fail,
    Exit,
    PrintUsage,
}

/// Where the shell's output goes.
pub enum Output {
    Stdout,
    File(File, String),
    Off,
}

/// `ShellState`.
pub struct Shell {
    pub db: Option<Database>,
    pub conn: Option<Connection>,
    pub db_filename: String,
    pub read_only: bool,
    /// `-storage-version`: the storage version a new database file is written in
    pub storage_version: Option<String>,
    pub mode: RenderMode,
    pub col_separator: String,
    pub row_separator: String,
    pub show_header: bool,
    pub header_set: bool,
    pub null_value: String,
    pub max_rows: usize,
    pub max_analyze_rows: Option<usize>,
    pub max_width: usize,
    pub col_width: Vec<i64>,
    pub columns: bool,
    pub large_number_rendering: Option<String>,
    pub decimal_separator: Option<char>,
    pub thousand_separator: Option<char>,
    pub dest_table: String,
    pub out: Output,
    /// `.once`: the output goes back to stdout after the next command
    pub out_count: usize,
    /// `doXdgOpen`: when the output is reset, open `temp_file` with start/open/xdg-open
    pub do_xdg_open: bool,
    /// `zTempFile`: the temporary file `.excel`, `.once -x` and `.once -e` write to
    pub temp_file: String,
    /// `PushOutputMode`: the output mode to go back to after the temporary file is opened
    pub prior_output_mode: Option<OutputMode>,
    pub bail: Bail,
    pub echo: bool,
    /// `SHFLG_Newlines`: `.mode insert` writes newlines as they are
    pub newlines: bool,
    pub timer: bool,
    /// `.status`: the rows and the time after a statement typed at the prompt
    pub status: bool,
    /// a line typed at the prompt runs
    typed: bool,
    /// what was typed at the prompt, for `.history`; `None` in a script
    pub history: Option<Vec<String>>,
    /// what `getenv` and `shell_history` read
    functions: functions::Shared,
    /// `.log`
    pub log: statement_log::StatementLog,
    /// `timerDigits`: the decimals of the real time
    pub timer_digits: usize,
    /// the files `.read` is reading, innermost last
    pub active_read_files: Vec<String>,
    pub count_changes: bool,
    pub last_changes: i64,
    pub total_changes: i64,
    pub safe_mode: bool,
    /// `-unsigned`: LOAD takes extension files that are not signed
    pub allow_unsigned: bool,
    pub stdin_is_interactive: bool,
    /// whether someone is typing at the prompt by now: what runs before it (files, commands) is over
    pub at_prompt: bool,
    pub stdout_is_console: bool,
    /// the last result, which `.last` renders and the `_` replacement scan reads (`ShellScanLastResult`)
    pub last_result: Arc<Mutex<Option<Arc<QueryResult>>>>,
    pub program_name: String,
    /// `ShellHighlight`'s settings
    pub highlighter: highlight::Highlighter,
    pub stderr_is_console: bool,
    /// `.render_completion`: the rest of a command of the history is suggested as one types
    pub suggestions: bool,
    /// `.pager`
    pub pager: pager::Pager,
    /// how long the pager was open in the line that runs, which the timer leaves out
    pub time_in_pager: std::time::Duration,
    /// `.prompt`
    pub prompt: prompt::Prompt,
    /// Ctrl+C while a typed line runs
    pub interrupts: interrupt::Interrupts,
    /// `.startup_text`: what is shown before the first prompt
    pub startup_text: startup::StartupText,
}

/// The output settings `PushOutputMode` saves: the mode, the shell flags it changes and the separators.
pub struct OutputMode {
    mode: RenderMode,
    echo: bool,
    newlines: bool,
    col_separator: String,
    row_separator: String,
}

/// How many bytes are printed between two looks at whether Ctrl+C was pressed.
const PRINTED_AT_ONCE: usize = 16 * 1024;

/// The program that opens a file with its default application.
const OPEN_COMMAND: &str = if cfg!(windows) {
    "start"
} else if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// `system("start/open/xdg-open FILE")`.
fn open_command(file: &str) -> std::process::Command {
    let mut command;
    if cfg!(windows) {
        // `start` is built into cmd; its first quoted argument is a window title
        command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
    } else {
        command = std::process::Command::new(OPEN_COMMAND);
    }
    command.arg(file);
    command
}

impl Drop for Shell {
    /// `~ShellState`: no viewer is opened while shutting down. The process exits with the shell: the last
    /// result's rows in memory are left to the exit to free, which frees them at once, rather than one chunk at a
    /// time.
    fn drop(&mut self) {
        self.do_xdg_open = false;
        self.reset_output();
        self.clear_temp_file();
        let last = self.last_result.lock().ok().and_then(|mut last| last.take());
        if let Some(Ok(mut result)) = last.map(Arc::try_unwrap) {
            result.collection.forget_memory_rows();
        }
    }
}

/// `SEP_*`.
pub const SEP_COLUMN: &str = "|";
pub const SEP_ROW: &str = "\n";
pub const SEP_TAB: &str = "\t";
pub const SEP_SPACE: &str = " ";
pub const SEP_COMMA: &str = ",";
pub const SEP_CRLF: &str = "\r\n";
pub const SEP_UNIT: &str = "\x1F";
/// The names `.mode` takes.
pub const OUTPUT_MODES: &str =
    "ascii box column csv duckbox html insert json jsonlines latex line list markdown quote table tabs tcl trash";
pub const SEP_RECORD: &str = "\x1E";

impl Shell {
    fn new(program_name: String) -> Self {
        Self {
            db: None,
            conn: None,
            db_filename: String::new(),
            read_only: false,
            storage_version: None,
            mode: RenderMode::DuckBox,
            col_separator: SEP_COLUMN.to_string(),
            row_separator: SEP_ROW.to_string(),
            show_header: true,
            header_set: false,
            null_value: "NULL".to_string(),
            max_rows: 40,
            max_analyze_rows: None,
            max_width: 0,
            col_width: Vec::new(),
            columns: false,
            large_number_rendering: None,
            decimal_separator: None,
            thousand_separator: None,
            dest_table: "\"table\"".to_string(),
            out: Output::Stdout,
            out_count: 0,
            do_xdg_open: false,
            temp_file: String::new(),
            prior_output_mode: None,
            bail: Bail::Automatic,
            echo: false,
            newlines: false,
            timer: false,
            status: true,
            typed: false,
            history: None,
            functions: functions::Shared::default(),
            log: statement_log::StatementLog::Off,
            timer_digits: 3,
            active_read_files: Vec::new(),
            count_changes: false,
            last_changes: 0,
            total_changes: 0,
            safe_mode: false,
            allow_unsigned: false,
            stdin_is_interactive: std::io::stdin().is_terminal(),
            at_prompt: false,
            stdout_is_console: std::io::stdout().is_terminal(),
            last_result: Arc::new(Mutex::new(None)),
            program_name,
            highlighter: {
                let mut highlighter = highlight::Highlighter::new();
                highlighter.apply_no_color(std::env::var_os("NO_COLOR").as_deref());
                highlighter
            },
            stderr_is_console: std::io::stderr().is_terminal(),
            suggestions: true,
            pager: pager::Pager::default(),
            time_in_pager: std::time::Duration::ZERO,
            prompt: prompt::Prompt::default(),
            interrupts: interrupt::Interrupts::default(),
            startup_text: startup::StartupText::All,
        }
    }

    /// Writes to the current output.
    pub fn print(&mut self, text: &str) {
        let result = match &mut self.out {
            Output::Stdout => {
                let mut stdout = std::io::stdout().lock();
                // in pieces, so that Ctrl+C stops a long result; a short text, such as the time, is still printed
                let mut pieces = text.as_bytes().chunks(PRINTED_AT_ONCE).enumerate();
                pieces.try_for_each(|(index, piece)| {
                    if index > 0 && self.interrupts.is_stopped() {
                        self.interrupts.cut_output();
                        return Ok(());
                    }
                    stdout.write_all(piece)
                })
            }
            Output::File(file, _) => file.write_all(text.as_bytes()),
            Output::Off => Ok(()),
        };
        if result.is_err() {
            // a closed pipe ends the shell (`SIGPIPE`)
            std::process::exit(1);
        }
    }

    pub fn flush(&mut self) {
        match &mut self.out {
            Output::Stdout => {
                let _ = std::io::stdout().flush();
            }
            Output::File(file, _) => {
                let _ = file.flush();
            }
            Output::Off => {}
        }
    }

    /// `PrintDatabaseError`: to stderr, on a line of its own.
    pub fn print_error(&mut self, message: &str) {
        self.flush();
        let highlight = self.highlighter.highlight_errors(self.stderr_is_console);
        let text = self.highlighter.database_error(message, highlight);
        let _ = std::io::stderr().lock().write_all(text.as_bytes());
    }

    /// What a highlighting command failed with, printed as C++ prints it.
    pub fn print_highlight_error(&mut self, error: highlight::HighlightError, typed: &str, usage: &str) {
        match error {
            highlight::HighlightError::Stderr(message) => self.eprint(&message),
            highlight::HighlightError::DatabaseError(message) => self.print_error(message.trim_end_matches('\n')),
            highlight::HighlightError::Usage => {
                let message = highlight::usage_error(typed, typed, usage);
                self.print_error(&message);
            }
            highlight::HighlightError::Failed => {}
        }
    }

    pub fn eprint(&mut self, message: &str) {
        self.flush();
        let _ = std::io::stderr().lock().write_all(message.as_bytes());
    }

    /// `ShellState::StringToBool`.
    pub fn string_to_bool(&mut self, arg: &str) -> bool {
        let digits = if let Some(hex) = arg.strip_prefix("0x") {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
        } else {
            !arg.is_empty() && arg.chars().all(|c| c.is_ascii_digit())
        };
        if digits {
            return string_to_int(arg) & 0xffff_ffff != 0;
        }
        if arg.eq_ignore_ascii_case("on") || arg.eq_ignore_ascii_case("yes") {
            return true;
        }
        if arg.eq_ignore_ascii_case("off") || arg.eq_ignore_ascii_case("no") {
            return false;
        }
        self.eprint(&format!("ERROR: Not a boolean value: \"{arg}\". Assuming \"no\".\n"));
        false
    }

    /// At the prompt, has the GPU opened while the first query is typed, where the database is large enough for one to use
    /// it: opening takes longer than many such queries. Tells whether it does.
    pub fn open_gpu_ahead(&mut self) -> bool {
        // (what is not a file is in memory, or on a network)
        self.at_prompt
            && self.conn().gpu_is_automatic()
            && std::fs::metadata(&self.db_filename).is_ok_and(|file| gpu_scan::open_ahead(file.len()))
    }

    /// `ShellState::OpenDB`.
    pub fn open_db(&mut self) -> Result<(), Error> {
        let db = if self.db_filename.is_empty() || self.db_filename == ":memory:" {
            Database::open_in_memory()?
        } else if let Some(version) = &self.storage_version {
            Database::open_with_storage_version(&self.db_filename, self.read_only, version)?
        } else {
            Database::open(&self.db_filename, self.read_only)?
        };
        let mut conn = db.connect()?;
        // `ShellScanLastResult`: `_` is the last result
        let last_result = self.last_result.clone();
        conn.add_replacement_scan(move |name| {
            if name != "_" {
                return None;
            }
            let result = last_result.lock().ok()?.clone();
            Some(
                result
                    .ok_or_else(|| {
                        Error::new(
                            pintaildb::ErrorKind::Binder,
                            "Failed to query last result \"_\": no result available",
                        )
                    })
                    .and_then(|result| {
                        // read only now, as the rows past the memory limit are in a temporary file
                        let chunks = result
                            .collection
                            .chunks()
                            .map(|chunk| chunk.map(std::borrow::Cow::into_owned))
                            .collect::<pintaildb::Result<Vec<_>>>()?;
                        Ok((result.names.clone(), result.types.clone(), Arc::new(chunks)))
                    }),
            )
        });
        if self.allow_unsigned {
            let _ = conn.query("SET allow_unsigned_extensions=true");
        }
        if self.safe_mode {
            let _ = conn.query("SET enable_external_access=false");
            let _ = conn.query("SET lock_configuration=true");
        }
        self.functions.register(&mut conn)?;
        self.conn = Some(conn);
        self.db = Some(db);
        Ok(())
    }

    /// The highlighter for help text: colors only when the output is a terminal, so a pipe or a file gets
    /// plain text.
    pub fn help_highlighter(&self) -> highlight::Highlighter {
        let mut highlighter = self.highlighter.clone();
        if !(matches!(self.out, Output::Stdout) && self.stdout_is_console) {
            highlighter.set_enabled(false);
        }
        highlighter
    }

    pub fn conn(&mut self) -> &mut Connection {
        if self.conn.is_none()
            && let Err(error) = self.open_db()
        {
            self.print_error(&error.to_string());
            std::process::exit(1);
        }
        self.conn.as_mut().expect("opened above")
    }

    /// Runs `sql` for a dot command. Ctrl+C stops it, and those the command would run after it.
    pub fn query(&mut self, sql: &str) -> Result<QueryResult, Error> {
        let handle = self.interrupts.statement()?;
        self.conn().with_interrupt(&handle, |conn| conn.query(sql))
    }

    /// `ShellState::SetOutputMode`.
    pub fn set_output_mode(&mut self, mode_name: &str, table: Option<&str>) -> bool {
        let n2 = mode_name.len();
        let prefix_of = |full: &str| n2 > 0 && full.starts_with(mode_name);
        let c2 = mode_name.chars().next().unwrap_or('\0');
        if table.is_some() && !(c2 == 'i' && prefix_of("insert")) {
            self.eprint("TABLE argument can only be used with .mode insert");
            return false;
        }
        if c2 == 'l' && n2 > 2 && prefix_of("lines") {
            self.mode = RenderMode::Line;
            self.row_separator = SEP_ROW.into();
        } else if c2 == 'c' && prefix_of("columns") {
            self.mode = RenderMode::Column;
            if self.header_set {
                self.show_header = true;
            }
            self.row_separator = SEP_ROW.into();
        } else if c2 == 'l' && n2 > 2 && prefix_of("list") {
            self.mode = RenderMode::List;
            self.col_separator = SEP_COLUMN.into();
            self.row_separator = SEP_ROW.into();
        } else if c2 == 'h' && prefix_of("html") {
            self.mode = RenderMode::Html;
        } else if c2 == 't' && prefix_of("tcl") {
            self.mode = RenderMode::Tcl;
            self.col_separator = SEP_SPACE.into();
            self.row_separator = SEP_ROW.into();
        } else if c2 == 'c' && prefix_of("csv") {
            self.mode = RenderMode::Csv;
            self.col_separator = SEP_COMMA.into();
            self.row_separator = SEP_CRLF.into();
        } else if c2 == 't' && prefix_of("tabs") {
            self.mode = RenderMode::List;
            self.col_separator = SEP_TAB.into();
        } else if c2 == 'i' && prefix_of("insert") {
            self.mode = RenderMode::Insert;
            self.dest_table = renderers::quoted_identifier(table.unwrap_or("table"));
        } else if c2 == 'q' && prefix_of("quote") {
            self.mode = RenderMode::Quote;
            self.col_separator = SEP_COMMA.into();
            self.row_separator = SEP_ROW.into();
        } else if c2 == 'a' && prefix_of("ascii") {
            self.mode = RenderMode::Ascii;
            self.col_separator = SEP_UNIT.into();
            self.row_separator = SEP_RECORD.into();
        } else if c2 == 'm' && prefix_of("markdown") {
            self.mode = RenderMode::Markdown;
        } else if c2 == 't' && prefix_of("table") {
            self.mode = RenderMode::Table;
        } else if c2 == 'b' && prefix_of("box") {
            self.mode = RenderMode::Box;
        } else if c2 == 'd' && prefix_of("duckbox") {
            self.mode = RenderMode::DuckBox;
        } else if c2 == 'j' && prefix_of("json") {
            self.mode = RenderMode::Json;
        } else if c2 == 'l' && prefix_of("latex") {
            self.mode = RenderMode::Latex;
        } else if c2 == 't' && prefix_of("trash") {
            self.mode = RenderMode::Trash;
        } else if c2 == 'j' && prefix_of("jsonlines") {
            self.mode = RenderMode::JsonLines;
        } else {
            let names: Vec<String> = OUTPUT_MODES.split(' ').map(String::from).collect();
            let candidates = pintaildb_common::string_util::candidates_error_message(&names, mode_name, "Did you mean");
            self.eprint(&format!("Error: mode should be one of: {OUTPUT_MODES} {candidates}\n"));
            return false;
        }
        true
    }

    /// The duckbox settings (`ModeDuckBoxRenderer`).
    pub fn box_config(&self, remove_limits: bool) -> box_renderer::BoxRendererConfig {
        use box_renderer::{BoxRendererConfig, LargeNumberRendering};
        let mut config = BoxRendererConfig {
            max_rows: self.max_rows,
            max_width: self.max_width,
            null_value: self.null_value.clone(),
            decimal_separator: self.decimal_separator,
            thousand_separator: self.thousand_separator,
            ..BoxRendererConfig::default()
        };
        if self.columns {
            config.render_mode = box_renderer::RenderMode::Columns;
        }
        let to_console = matches!(self.out, Output::Stdout) && self.stdout_is_console;
        if config.max_width == 0 && !to_console {
            config.max_width = usize::MAX;
        }
        if matches!(self.out, Output::File(..)) {
            config.max_rows = usize::MAX;
        }
        config.max_analyze_rows = self
            .max_analyze_rows
            .unwrap_or(if to_console { 100_000 } else { usize::MAX });
        config.large_number_rendering = match self.large_number_rendering.as_deref() {
            Some("all") => LargeNumberRendering::All,
            Some("footer") => LargeNumberRendering::Footer,
            Some(_) => LargeNumberRendering::None,
            None if to_console => LargeNumberRendering::Footer,
            None => LargeNumberRendering::None,
        };
        if self.pager.mode != pager::PagerMode::Off {
            config.hidden_rows_hint = "use .last to show entire result".to_string();
        }
        if remove_limits {
            config.max_rows = usize::MAX;
            config.max_width = usize::MAX;
        }
        config
    }

    /// Draws a result in `mode`.
    pub fn render_result(&mut self, mode: RenderMode, result: &QueryResult, remove_limits: bool) {
        let text = match mode {
            RenderMode::Trash => return,
            RenderMode::DuckBox | RenderMode::Explain | RenderMode::Pretty => {
                let config = self.box_config(remove_limits);
                box_renderer::render(&config, &result.names, &result.types, result)
            }
            _ => renderers::render(self, mode, result),
        };
        if self.interrupts.is_stopped() {
            self.interrupts.cut_output();
            return;
        }
        let kind = match mode {
            RenderMode::DuckBox | RenderMode::Explain | RenderMode::Pretty if remove_limits => pager::Kind::Drawn,
            RenderMode::DuckBox | RenderMode::Explain | RenderMode::Pretty => self.pager.box_of(self.max_rows),
            _ => pager::Kind::Text,
        };
        self.show(&text, kind);
    }

    /// `ShellState::ExecuteSQL`: runs each statement of `sql`, stopping at the first that fails.
    pub fn execute_sql(&mut self, sql: &str) -> bool {
        self.execute_sql_then(sql, false)
    }

    /// [`Self::execute_sql`], with whether the shell exits after it (`exits`): nothing reads the result of the last
    /// statement again then.
    fn execute_sql_then(&mut self, sql: &str, exits: bool) -> bool {
        let mut settings = self.conn().parser_settings();
        // before the engine parses, as a parse error ends an open transaction
        let queries = table_name::queries(sql, &settings);
        let sql = queries.as_ref().map_or(sql, |queries| &queries.sql);
        // parsed once, as the engine parses: the statements run as parsed here
        let mut statements: VecDeque<(Statement, String)> = match self.conn().parse_with_text(sql) {
            Ok(statements) => statements.into(),
            Err(error) => {
                let message = format_error(&error, sql);
                self.log_statement(sql, Duration::ZERO, Some(&message));
                self.print_error(&message);
                return false;
            }
        };
        while let Some((statement, text)) = statements.pop_front() {
            let text = text.trim_start();
            let table_name = queries.as_ref().and_then(|queries| queries.name_of(text));
            if self.echo {
                let shown = if text.is_empty() { sql } else { text };
                self.print(&format!("{shown}\n"));
            }
            if !self.execute_statement(statement, text, table_name, exits && statements.is_empty()) {
                return false;
            }
            // a statement that changed how SQL parses (`SET integer_division = true; SELECT 1 / 2`) has the rest
            // parsed again, as the engine would parse each statement when it runs
            if !statements.is_empty() && self.conn().parser_settings() != settings {
                settings = self.conn().parser_settings();
                let rest: String = statements.iter().map(|(_, text)| text.as_str()).collect();
                statements = match self.conn().parse_with_text(&rest) {
                    Ok(statements) => statements.into(),
                    Err(error) => {
                        let message = format_error(&error, &rest);
                        self.log_statement(&rest, Duration::ZERO, Some(&message));
                        self.print_error(&message);
                        return false;
                    }
                };
            }
        }
        true
    }

    /// How many rows at each end of the result of `statement` are enough to draw it, if it is drawn as a box that
    /// leaves out the rows between: a box shows all of a result of up to three rows more than its limit.
    fn shown_ends(&self, statement: &Statement) -> Option<usize> {
        if !matches!(statement, Statement::Select(_))
            || !matches!(self.mode, RenderMode::DuckBox | RenderMode::Pretty)
            || describe_table_name(statement).is_some()
        {
            return None;
        }
        let keep = self.box_config(false).max_rows.checked_add(3)?;
        // (more than a few rows are gathered as any result, which may go to a temporary file)
        (keep <= pintaildb_common::STANDARD_VECTOR_SIZE).then_some(keep)
    }

    /// `ShellState::ExecuteStatement`. With `exits`, it is the last one the shell runs, and only the rows it shows are
    /// kept: C++ keeps them all, for `.last` and `_`, which can't follow. `table_name` is what was typed for it, if that
    /// was only the name of a table.
    fn execute_statement(&mut self, statement: Statement, text: &str, table_name: Option<&str>, exits: bool) -> bool {
        if !matches!(statement, Statement::Prepare { .. }) && has_anonymous_parameters(text) {
            self.print_error(
                "Prepared statement parameters cannot be used directly\nTo use prepared statement parameters, use \
                 PREPARE to prepare a statement, followed by EXECUTE",
            );
            return false;
        }
        let ends = if exits { self.shown_ends(&statement) } else { None };
        // the shell reads the statement again to draw its result
        let start = Instant::now();
        let result = self.interrupts.statement().and_then(|handle| {
            self.conn().with_interrupt(&handle, |conn| match ends {
                Some(keep) => conn.query_parsed_ends(statement.clone(), text, keep),
                None => conn.query_parsed(statement.clone(), text),
            })
        });
        let elapsed = start.elapsed();
        if let Some(conn) = &self.conn {
            self.functions.note_settings(conn);
        }
        let statement = &statement;
        let result = match result {
            Ok(result) => {
                self.log_statement(text, elapsed, None);
                result
            }
            Err(error) => {
                let message = table_name
                    .filter(|_| error.kind == pintaildb::ErrorKind::Catalog)
                    .and_then(|name| misspelled_statement(name, &self.conn().parser_settings()))
                    .unwrap_or_else(|| format_error(&error, text));
                self.log_statement(text, elapsed, Some(&message));
                self.print_error(&message);
                return false;
            }
        };
        let changed_rows = matches!(
            statement,
            Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Merge(_)
                | Statement::Copy(_)
        ) && result.names.len() == 1
            && result.names[0] == "Count";
        if changed_rows {
            if result.row_count() == 1 {
                let value = result.value(0, 0);
                if let Ok(count) = value.try_to_string().unwrap_or_default().parse::<i64>() {
                    self.last_changes = count;
                    self.total_changes += count;
                }
            }
            self.print_status(written(statement, &result), elapsed);
            return true;
        }
        if result.column_count() == 0 || !returns_rows(statement, &result) {
            self.print_status(written(statement, &result), elapsed);
            return true;
        }
        if self.mode == RenderMode::DuckBox
            && let Some(table_name) = describe_table_name(statement)
            && result.names.len() == 6
            && result.names[0] == "column_name"
            && result.names[1] == "column_type"
        {
            self.render_describe(&table_name, &result);
            self.set_last_result(result);
            self.print_status(status::Outcome::Done, elapsed);
            return true;
        }
        let rendered = match statement {
            Statement::Multi(statements) => statements.last().unwrap_or(statement),
            other => other,
        };
        let mode = if matches!(rendered, Statement::Explain { .. }) && self.mode == RenderMode::DuckBox {
            RenderMode::Explain
        } else {
            self.mode
        };
        if mode == RenderMode::Explain {
            self.render_explain(&result);
        } else {
            self.render_result(mode, &result, false);
        }
        let rows = result.row_count();
        self.set_last_result(result);
        match mode {
            RenderMode::Explain => self.print_status(status::Outcome::Done, elapsed),
            RenderMode::DuckBox | RenderMode::Pretty => self.print_status(status::Outcome::Rows(rows), elapsed),
            // the result as it is, to copy it
            _ => {}
        }
        true
    }

    /// `.log`: what ran and how it ended. A log that can't be written is closed, with a message.
    fn log_statement(&mut self, text: &str, elapsed: Duration, error: Option<&str>) {
        if !self.log.is_on() {
            return;
        }
        self.flush();
        if let Err(problem) = self.log.write(text, elapsed, error) {
            self.log = statement_log::StatementLog::Off;
            self.eprint(&format!("The log is off, as it can't be written: {problem}\n"));
        }
    }

    /// The line after a statement typed at the prompt; `.timer on` prints its own.
    fn print_status(&mut self, outcome: status::Outcome, elapsed: Duration) {
        let to_console = matches!(self.out, Output::Stdout) && self.stdout_is_console;
        if !self.typed || !self.status || self.timer || !to_console || self.interrupts.is_stopped() {
            return;
        }
        let line = status::line(outcome, elapsed);
        let line = self.highlighter.text(&line, highlight::HighlightElementType::Footer);
        self.print(&format!("{line}\n"));
    }

    fn set_last_result(&mut self, result: QueryResult) {
        if let Ok(mut last) = self.last_result.lock() {
            *last = Some(Arc::new(result));
        }
    }

    /// `ModeDescribeRenderer`: the columns DESCRIBE lists, drawn as a table's metadata.
    fn render_describe(&mut self, table_name: &str, result: &QueryResult) {
        let text = |column: usize, row: usize| -> Option<String> {
            let value = result.value(column, row);
            (!value.is_null()).then(|| value.try_to_string().unwrap_or_default())
        };
        let mut table = table_metadata::TableInfo {
            table_name: table_name.to_string(),
            ..Default::default()
        };
        for row in 0..result.row_count() {
            let key = text(3, row);
            table.columns.push(table_metadata::ColumnInfo {
                name: text(0, row).unwrap_or_default(),
                ty: text(1, row).unwrap_or_default(),
                is_not_null: text(2, row).as_deref() == Some("NO"),
                is_primary_key: key.as_deref() == Some("PRI"),
                is_unique: key.as_deref() == Some("UNI"),
                default_value: text(4, row).unwrap_or_default(),
            });
        }
        self.render_table_metadata(&[table]);
    }

    /// `ShellState::RenderTableMetadata`.
    pub fn render_table_metadata(&mut self, tables: &[table_metadata::TableInfo]) {
        let config = table_metadata::MetadataConfig {
            max_width: table_metadata::max_render_width(self.max_width),
            compact: false,
        };
        let text = table_metadata::render_table_metadata(&config, tables);
        self.show(&text, pager::Kind::Drawn);
    }

    /// `ModeExplainRenderer`: the plan text of each row.
    fn render_explain(&mut self, result: &QueryResult) {
        if result.column_count() == 2 {
            let mut text = String::new();
            for row in 0..result.row_count() {
                let value = result.value(1, row);
                text.push_str(&value.try_to_string().unwrap_or_default());
                text.push('\n');
            }
            self.show(&text, pager::Kind::Drawn);
        } else {
            self.render_result(RenderMode::DuckBox, result, false);
        }
    }

    /// `ShellState::RunOneSqlLine`.
    fn run_one_sql_line(&mut self, sql: &str) -> usize {
        let start = (Instant::now(), cpu_times());
        self.time_in_pager = std::time::Duration::ZERO;
        let success = self.execute_sql(sql);
        self.end_timer(start);
        if !success {
            return 1;
        }
        if self.count_changes {
            let text = format!(
                "changes: {:3}   total_changes: {}\n",
                self.last_changes, self.total_changes
            );
            self.print(&text);
        }
        0
    }

    fn end_timer(&mut self, start: (Instant, (f64, f64))) {
        if self.timer {
            let elapsed = start.0.elapsed().saturating_sub(self.time_in_pager).as_secs_f64();
            let (user, sys) = cpu_times();
            let (user, sys) = (user - start.1.0, sys - start.1.1);
            let digits = self.timer_digits;
            self.print(&format!(
                "Run Time (s): real {elapsed:.digits$} user {user:.6} sys {sys:.6}\n"
            ));
        }
    }

    pub fn bail_on_error(&self, mode: InputMode) -> bool {
        match self.bail {
            Bail::Bail => true,
            Bail::DontBail => false,
            Bail::Automatic => matches!(mode, InputMode::File | InputMode::PintaildbRc),
        }
    }

    /// `ShellState::ProcessInput`: the number of errors is returned as 0 or 1; `exit` is set by `.exit`.
    pub fn process_input(&mut self, input: &mut dyn LineSource, mode: InputMode) -> InputOutcome {
        let interactive = input.is_interactive();
        let mut sql = String::new();
        let mut errors = 0usize;
        loop {
            if errors > 0 && self.bail_on_error(mode) && !interactive {
                break;
            }
            if interactive {
                if self.interrupts.end_line() {
                    self.eprint("\nInterrupted: the output is not complete.\n");
                }
            } else if self.interrupts.is_stopped() {
                // Ctrl+C in a `.read` stops the file, also with `.bail off`
                return InputOutcome {
                    errors: errors.max(1),
                    exit: false,
                };
            }
            self.flush();
            let Some(line) = input.next_line_in(self, &sql) else {
                if interactive {
                    println!();
                }
                break;
            };
            if interactive && line == "\u{3}" {
                // Ctrl-C: the statement typed so far is dropped
                sql.clear();
                continue;
            }
            let (lines_before, last_line) = multiline::last_line(&line);
            if interactive && let Some(request) = edit::request(last_line) {
                let mut typed = sql.clone();
                if !lines_before.is_empty() {
                    if !typed.is_empty() {
                        typed.push('\n');
                    }
                    typed.push_str(lines_before);
                }
                let edited = edit::text_of(request, &typed, &input.history()).and_then(|text| edit::edit(self, &text));
                match edited {
                    Ok(text) => {
                        sql.clear();
                        input.start_with(text);
                    }
                    Err(message) => {
                        self.eprint(&format!("{message}\n"));
                        if sql.is_empty() && !typed.is_empty() {
                            // back to the prompt, as it was
                            input.start_with(format!("{typed}\n"));
                        } else {
                            sql = typed;
                        }
                    }
                }
                continue;
            }
            if interactive {
                self.interrupts.begin_line();
            }
            if sql.is_empty() && all_whitespace(&line) {
                if self.echo {
                    self.print(&format!("{line}\n"));
                }
                continue;
            }
            if sql.is_empty() && (line.starts_with('.') || line.starts_with('#')) {
                if self.echo {
                    self.print(&format!("{line}\n"));
                }
                if line.starts_with('.') {
                    input.add_history(&line);
                    self.history = interactive.then(|| input.history());
                    let outcome = commands::do_meta_command(self, &line);
                    self.history = None;
                    match outcome {
                        MetaOutcome::Exit => return InputOutcome { errors, exit: true },
                        MetaOutcome::Error => errors += 1,
                        MetaOutcome::Ok => {}
                    }
                }
                continue;
            }
            if interactive
                && sql.is_empty()
                && let Some(hint) = words::hint(&line)
            {
                println!("{hint}");
                continue;
            }
            let prior = sql.len();
            if sql.is_empty() {
                sql.push_str(line.trim_start());
            } else {
                sql.push('\n');
                sql.push_str(&line);
            }
            if sql[prior..].contains(';') && sql_is_complete(&sql) {
                input.add_history(&sql);
                if interactive {
                    self.functions.set_history(input.history());
                }
                self.typed = interactive;
                errors += self.run_one_sql_line(&sql);
                self.typed = false;
                sql.clear();
                self.after_command();
            } else if interactive
                && (prior > 0 || line.contains('\n'))
                && let Some(hint) = words::hint_in_statement(last_line)
            {
                println!("{hint}");
                if prior == 0 {
                    // back to the prompt, to go on with it
                    input.start_with(format!("{sql}\n"));
                    sql.clear();
                }
            } else if all_whitespace(&sql) {
                if self.echo {
                    self.print(&format!("{sql}\n"));
                }
                sql.clear();
            }
        }
        if !sql.is_empty() && !all_whitespace(&sql) {
            errors += self.run_one_sql_line(&sql);
        }
        InputOutcome { errors, exit: false }
    }

    /// `.once`: the output returns to stdout after one command.
    pub fn after_command(&mut self) {
        if self.out_count > 0 {
            self.out_count = 0;
            self.reset_output();
        }
    }

    /// `ShellState::ResetOutput`: the output goes back to stdout. If it went to a temporary file for
    /// `.excel` (or `-x`/`-e`), that file is opened with start/open/xdg-open first.
    pub fn reset_output(&mut self) {
        self.flush();
        // dropping the file closes it before it is opened
        self.out = Output::Stdout;
        if self.do_xdg_open {
            let mut command = open_command(&self.temp_file);
            let shown = format!("{} {}", OPEN_COMMAND, self.temp_file);
            if self
                .interrupts
                .with_program(|| command.status())
                .is_ok_and(|status| status.success())
            {
                // give the program time to read the file before the next command may delete it
                std::thread::sleep(std::time::Duration::from_secs(2));
            } else {
                self.eprint(&format!("Failed: [{shown}]\n"));
            }
            self.pop_output_mode();
            self.do_xdg_open = false;
        }
    }

    /// `ShellState::PushOutputMode`.
    pub fn push_output_mode(&mut self) {
        self.prior_output_mode = Some(OutputMode {
            mode: self.mode,
            echo: self.echo,
            newlines: self.newlines,
            col_separator: self.col_separator.clone(),
            row_separator: self.row_separator.clone(),
        });
    }

    /// `ShellState::PopOutputMode`.
    fn pop_output_mode(&mut self) {
        if let Some(prior) = self.prior_output_mode.take() {
            self.mode = prior.mode;
            self.echo = prior.echo;
            self.newlines = prior.newlines;
            self.col_separator = prior.col_separator;
            self.row_separator = prior.row_separator;
        }
    }

    /// `ShellState::ClearTempFile`: deletes the temporary file, unless it is still to be opened.
    pub fn clear_temp_file(&mut self) {
        if self.temp_file.is_empty() || self.do_xdg_open {
            return;
        }
        if std::fs::remove_file(&self.temp_file).is_err() {
            return;
        }
        self.temp_file.clear();
    }

    /// `ShellState::NewTempFile`: a new temporary file name ending in `.suffix`, in $TEMP, $TMP, $TMPDIR (a folder of the user's own on
    /// a Mac) or /tmp.
    pub fn new_temp_file(&mut self, suffix: &str) {
        use std::hash::{BuildHasher, Hasher};
        self.clear_temp_file();
        let directory = std::env::var("TEMP")
            .or_else(|_| std::env::var("TMP"))
            .or_else(|_| std::env::var("TMPDIR"))
            .unwrap_or_else(|_| if cfg!(windows) { "\\tmp" } else { "/tmp" }.to_string());
        // `GenerateRandomBytes`: the standard library's random hash keys
        let random = std::collections::hash_map::RandomState::new().build_hasher().finish();
        self.temp_file = format!("{directory}/temp{random:x}.{suffix}");
    }

    /// `ShellState::ProcessFile`.
    pub fn process_file(&mut self, file: &str, mode: InputMode) -> InputOutcome {
        match File::open(file) {
            Ok(f) => {
                let mut reader = ReaderInput(BufReader::new(f));
                self.process_input(&mut reader, mode)
            }
            Err(_) => {
                if mode != InputMode::PintaildbRc {
                    self.print_error(&format!("IO Error: Failed to open file \"{file}\""));
                    return InputOutcome { errors: 1, exit: false };
                }
                InputOutcome { errors: 0, exit: false }
            }
        }
    }

    /// `ShellState::RunInitialCommand`: `-c`, `-s` and `-cmd`; with `exits`, the shell exits after it.
    fn run_initial_command(&mut self, sql: &str, bail: bool, exits: bool) -> i32 {
        if sql.starts_with('.') {
            match commands::do_meta_command(self, sql) {
                MetaOutcome::Error if bail => return 1,
                MetaOutcome::Exit if bail => return 0,
                _ => {}
            }
        } else {
            let start = (Instant::now(), cpu_times());
            let ok = self.execute_sql_then(sql, exits);
            self.end_timer(start);
            if !ok && bail {
                return 1;
            }
        }
        0
    }

    /// Whether the start shows the bird: on a terminal that has colors and room for it.
    fn shows_bird(&self) -> bool {
        self.stdout_is_console
            && self.highlighter.is_enabled()
            && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
            && box_renderer::terminal_width() >= startup::BIRD_WIDTH
    }

    /// `PintailDB::LibraryVersion` and `ReleaseCodename`: the engine has no version functions yet, so
    /// this is the crate's version.
    pub fn version() -> String {
        format!("v{} (pintaildb)", env!("CARGO_PKG_VERSION"))
    }
}

/// What a statement whose result isn't shown did: the rows it counted, if it counts them.
fn written(statement: &Statement, result: &QueryResult) -> status::Outcome {
    if result.names.len() == 1
        && result.names[0] == "Count"
        && result.row_count() == 1
        && let Ok(count) = result.value(0, 0).try_to_string().unwrap_or_default().parse()
    {
        return status::Outcome::Changed(count, status::change(statement));
    }
    status::Outcome::Done
}

/// `StatementReturnType::QUERY_RESULT`: whether the statement's result is rows to show (the
/// others answer with a `Count` or `Success` column, which the shell does not show).
fn returns_rows(statement: &Statement, result: &QueryResult) -> bool {
    let status = |name: &str| result.names.len() == 1 && result.names[0] == name;
    // the result of a statement that returns nothing (`StatementReturnType::NOTHING`)
    if status("Success") && result.row_count() == 0 && result.types[0].id() == pintaildb::LogicalTypeId::Boolean {
        return false;
    }
    match statement {
        Statement::Select(_) | Statement::Explain { .. } | Statement::Call(_) => true,
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Copy(_) => !status("Count"),
        // with `SKIP_DAMAGED_ROWS`, the rows left out
        Statement::Attach(_) => !status("Success"),
        Statement::Pragma(_) | Statement::Execute { .. } => {
            !(status("Count") || (status("Success") && result.row_count() == 0))
        }
        Statement::Multi(statements) => statements.last().is_some_and(|last| returns_rows(last, result)),
        _ => false,
    }
}

/// `ShellState::UseDescribeRenderMode`: for `DESCRIBE name`, `DESCRIBE (query)` and `SHOW name`, the
/// name the table metadata is drawn under.
fn describe_table_name(statement: &Statement) -> Option<String> {
    use pintaildb_parser::ast::{ExprKind, QueryNodeKind, ShowType, TableRefKind};
    // `RenderedStatement`: of the statements one expands into, the last is shown
    let statement = match statement {
        Statement::Multi(statements) => statements.last()?,
        other => other,
    };
    let Statement::Select(select) = statement else {
        return None;
    };
    let QueryNodeKind::Select(node) = &select.node.kind else {
        return None;
    };
    if node.select_list.len() != 1 || !matches!(node.select_list[0].kind, ExprKind::Star(_)) {
        return None;
    }
    let TableRefKind::Show(show) = &node.from_table.kind else {
        return None;
    };
    let name = show.name.as_ref().map(|n| n.name.clone()).filter(|n| !n.is_empty());
    let is_show = show.show_type == ShowType::Show && (name.is_some() || show.query.is_some());
    if show.show_type != ShowType::Describe && !is_show {
        return None;
    }
    if let Some(name) = name {
        return Some(name);
    }
    if let Some(query) = &show.query
        && let QueryNodeKind::Select(inner) = &query.kind
        && let TableRefKind::BaseTable { name, .. } = &inner.from_table.kind
    {
        return Some(name.name.clone());
    }
    Some("Describe".to_string())
}

/// `SQLStatement::has_anonymous_parameters`: a `?` parameter in the statement.
fn has_anonymous_parameters(text: &str) -> bool {
    pintaildb_parser::tokenizer::tokenize(text).is_ok_and(|tokens| {
        tokens
            .iter()
            .any(|t| t.token_type == pintaildb_parser::tokenizer::TokenType::Operator && t.text == "?")
    })
}

/// Where the shell reads its input from (`OneInputLine`).
pub trait LineSource {
    /// The next line without its line ending, or `None` at the end of the input.
    fn next_line(&mut self, continuation: bool) -> Option<String>;
    /// [`Self::next_line`] for the shell, with `pending` the statement typed so far: the
    /// interactive input completes on the shell's connection.
    fn next_line_in(&mut self, _shell: &mut Shell, pending: &str) -> Option<String> {
        self.next_line(!pending.is_empty())
    }
    fn is_interactive(&self) -> bool {
        false
    }
    fn add_history(&mut self, _entry: &str) {}
    /// What was typed at the prompt, the oldest first.
    fn history(&self) -> Vec<String> {
        Vec::new()
    }
    /// Has the next line start with `text`.
    fn start_with(&mut self, _text: String) {}
}

/// Input from a file or a pipe.
pub struct ReaderInput<R: BufRead>(pub R);

impl<R: BufRead> LineSource for ReaderInput<R> {
    fn next_line(&mut self, _continuation: bool) -> Option<String> {
        let mut line = Vec::new();
        match self.0.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if line.ends_with(b"\n") {
                    line.pop();
                    if line.ends_with(b"\r") {
                        line.pop();
                    }
                }
                Some(String::from_utf8_lossy(&line).into_owned())
            }
        }
    }
}

/// The line editor's helper: the input is highlighted as it is typed (`linenoise_format`).
struct EditorHelper {
    highlighter: highlight::Highlighter,
    /// the shell's connection, lent for the time of one `readline` so Tab can run
    /// `sql_auto_complete` on it
    conn: std::cell::RefCell<Option<Connection>>,
    /// a second connection to the database, on which Tab reads the columns of files
    reader: std::cell::RefCell<Option<Connection>>,
    /// the lines of the statement before those being edited, each with its `\n`: only a statement too high for the
    /// window has some
    pending: String,
    /// where the input is drawn, if that is a terminal
    window: Option<multiline::Window>,
    /// whether the rest of a command of the history is suggested
    suggestions: bool,
    /// what the last Tab offered, to find the inserted one again in `update`
    offered: std::cell::RefCell<Vec<completion::Completion>>,
}

impl rustyline::completion::Completer for EditorHelper {
    type Candidate = completion::Candidate;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Self::Candidate>)> {
        // a dot command or `#` only counts at the start of the statement
        let (text, offset) = if self.pending.is_empty() {
            (line[..pos].to_string(), 0)
        } else {
            (format!("{}{}", self.pending, &line[..pos]), self.pending.len())
        };
        let found = completion::completions(
            self.conn.borrow_mut().as_mut(),
            self.reader.borrow_mut().as_mut(),
            &text,
        );
        // a completion can only change what is being edited
        let found = found.into_iter().filter(|c| c.start >= offset).collect();
        let (start, mut offered) = completion::offered(found, &text);
        for completion in &mut offered {
            completion.start -= offset;
        }
        *self.offered.borrow_mut() = offered.clone();
        let start = start.saturating_sub(offset).min(pos);
        Ok((start, completion::candidates(offered)))
    }

    fn update(
        &self,
        line: &mut rustyline::line_buffer::LineBuffer,
        start: usize,
        elected: &str,
        changes: &mut rustyline::Changeset,
    ) {
        let pos = line.pos();
        let end = self
            .offered
            .borrow()
            .iter()
            .find(|c| c.text == elected)
            .map_or(pos, |c| completion::replaced_end(line.as_str(), pos, c));
        line.replace(start..end, elected, changes);
    }
}

impl rustyline::hint::Hinter for EditorHelper {
    type Hint = hints::Suggestion;

    fn hint(&self, line: &str, pos: usize, ctx: &rustyline::Context<'_>) -> Option<hints::Suggestion> {
        let history = ctx.history();
        // without its color it would look typed; and Up and Down show whole commands
        if !self.suggestions
            || !self.highlighter.is_enabled()
            || pos < line.len()
            || ctx.history_index() != history.len()
        {
            return None;
        }
        let commands: Vec<_> = (0..history.len())
            .rev()
            .filter_map(|at| {
                let found = history.get(at, rustyline::history::SearchDirection::Reverse);
                Some(found.ok()??.entry)
            })
            .collect();
        hints::suggestion(commands.iter().map(|command| command.as_ref()), &self.pending, line)
    }
}

impl rustyline::validate::Validator for EditorHelper {
    /// What Enter does: an unfinished statement (`Incomplete`) gets another line, and everything else goes to the shell.
    fn validate(
        &self,
        context: &mut rustyline::validate::ValidationContext<'_>,
    ) -> rustyline::Result<rustyline::validate::ValidationResult> {
        use rustyline::validate::ValidationResult;
        let input = context.input();
        let goes_on =
            self.window.is_some_and(|window| window.has_room(input)) && multiline::goes_on(&self.pending, input);
        Ok(if goes_on {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Valid(None)
        })
    }
}

impl rustyline::highlight::Highlighter for EditorHelper {
    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> std::borrow::Cow<'l, str> {
        std::borrow::Cow::Owned(self.highlighter.highlight_sql(line))
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> std::borrow::Cow<'h, str> {
        std::borrow::Cow::Owned(format!("\x1b[90m{hint}\x1b[0m"))
    }

    fn highlight_char(&self, _line: &str, _pos: usize, _kind: rustyline::highlight::CmdKind) -> bool {
        self.highlighter.is_enabled()
    }
}

impl rustyline::Helper for EditorHelper {}

/// How many commands the history keeps (`LINENOISE_DEFAULT_HISTORY_MAX_LEN`).
const HISTORY_LENGTH: usize = 1000;

/// Input typed at a terminal, with line editing and the history in `~/.pintaildb_history` (linenoise in C++).
struct Interactive {
    editor: rustyline::Editor<EditorHelper, rustyline::history::FileHistory>,
    /// the prompt to show next: plain, and with colors
    prompt: (String, String),
    history: Option<String>,
    /// what the file gets: all but the commands with a password or a key
    saved: rustyline::history::FileHistory,
    /// what the next line starts with
    start: String,
}

impl Interactive {
    fn new(highlighter: highlight::Highlighter) -> Option<Self> {
        let config = rustyline::Config::builder()
            .completion_type(rustyline::CompletionType::List)
            .max_history_size(HISTORY_LENGTH)
            .ok()?
            .build();
        let mut saved = rustyline::history::FileHistory::with_config(&config);
        let mut editor = rustyline::Editor::with_config(config).ok()?;
        editor.set_helper(Some(EditorHelper {
            highlighter,
            conn: std::cell::RefCell::new(None),
            reader: std::cell::RefCell::new(None),
            pending: String::new(),
            window: None,
            suggestions: false,
            offered: std::cell::RefCell::new(Vec::new()),
        }));
        shortcuts::bind_shortcuts(&mut editor);
        hints::bind_keys(&mut editor);
        let history = std::env::var("PINTAILDB_HISTORY").ok().or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| format!("{home}/.pintaildb_history"))
        });
        if let Some(path) = &history {
            let _ = editor.load_history(path);
            let _ = saved.load(path.as_ref());
        }
        Some(Self {
            editor,
            prompt: Default::default(),
            history,
            saved,
            start: String::new(),
        })
    }
}

impl LineSource for Interactive {
    fn next_line_in(&mut self, shell: &mut Shell, pending: &str) -> Option<String> {
        self.prompt = if pending.is_empty() {
            shell.prompt.show(shell)
        } else {
            (shell.prompt.continuation.clone(), shell.prompt.continuation.clone())
        };
        // from a pipe (`-interactive`), each line comes alone
        let size = std::io::stdin().is_terminal().then(|| self.editor.dimensions());
        let window = size.flatten().map(|(columns, rows)| multiline::Window {
            columns: columns.into(),
            rows: rows.into(),
            prompt: pintaildb_common::render_width::render_width(&self.prompt.0),
        });
        if let Some(helper) = self.editor.helper_mut() {
            helper.window = window;
            *helper.conn.get_mut() = shell.conn.take();
            *helper.reader.get_mut() = shell.db.as_ref().and_then(|db| db.connect().ok());
            // `.highlight` and the like may have changed them
            helper.highlighter = shell.highlighter.clone();
            helper.suggestions = shell.suggestions;
            helper.pending = if pending.is_empty() {
                String::new()
            } else {
                format!("{pending}\n")
            };
        }
        let line = self.next_line(!pending.is_empty());
        if let Some(helper) = self.editor.helper_mut() {
            *helper.reader.get_mut() = None;
        }
        if let Some(conn) = self.editor.helper_mut().and_then(|helper| helper.conn.get_mut().take()) {
            shell.conn = Some(conn);
        }
        line
    }

    fn next_line(&mut self, _continuation: bool) -> Option<String> {
        let start = std::mem::take(&mut self.start);
        match self.editor.readline_with_initial(&self.prompt, (&start, "")) {
            Ok(line) => Some(line),
            Err(rustyline::error::ReadlineError::Interrupted) => Some("\u{3}".to_string()),
            Err(_) => None,
        }
    }

    fn is_interactive(&self) -> bool {
        true
    }

    fn add_history(&mut self, entry: &str) {
        let _ = self.editor.add_history_entry(entry);
        // at once, before the entry runs: the shell may be ended while it does
        if let Some(path) = &self.history
            && !secrets::carries_secret(entry)
        {
            let _ = self.saved.add(entry);
            let _ = self.saved.append(path.as_ref());
        }
    }

    fn history(&self) -> Vec<String> {
        self.editor.history().iter().cloned().collect()
    }

    fn start_with(&mut self, text: String) {
        self.start = text;
    }
}

/// What processing input ended with.
pub struct InputOutcome {
    pub errors: usize,
    pub exit: bool,
}

/// What a dot command ended with (as `DoMetaCommand`'s return code).
pub enum MetaOutcome {
    Ok,
    Error,
    Exit,
}

/// `ShellState::StringToInt`.
pub fn string_to_int(arg: &str) -> i64 {
    let (negative, digits) = match arg.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, arg.strip_prefix('+').unwrap_or(arg)),
    };
    let mut value: i64 = 0;
    if let Some(hex) = digits.strip_prefix("0x") {
        for c in hex.chars() {
            let Some(d) = c.to_digit(16) else { break };
            value = value.wrapping_mul(16).wrapping_add(d as i64);
        }
    } else {
        let mut rest = digits;
        while let Some(c) = rest.chars().next() {
            let Some(d) = c.to_digit(10) else { break };
            value = value.wrapping_mul(10).wrapping_add(d as i64);
            rest = &rest[1..];
        }
        // the size suffixes of `integerValue`
        let multiplier = match rest.to_ascii_lowercase().as_str() {
            "kib" => 1024,
            "mib" => 1024 * 1024,
            "gib" => 1024 * 1024 * 1024,
            "kb" => 1000,
            "mb" => 1_000_000,
            "gb" => 1_000_000_000,
            "k" => 1000,
            "m" => 1_000_000,
            "g" => 1_000_000_000,
            _ => 1,
        };
        value = value.wrapping_mul(multiplier);
    }
    if negative { -value } else { value }
}

/// `_all_whitespace`: only spaces and comments.
fn all_whitespace(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            if i >= bytes.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        return false;
    }
    true
}

/// `Parser::IsQueryComplete`, approximated: the text ends in a `;` outside quotes and comments.
fn sql_is_complete(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut terminated = false;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'\'' | b'"' => {
                let quote = c;
                i += 1;
                loop {
                    if i >= bytes.len() {
                        return false;
                    }
                    if bytes[i] == quote {
                        if bytes.get(i + 1) == Some(&quote) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                terminated = false;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut depth = 1;
                while depth > 0 {
                    if i + 1 >= bytes.len() {
                        return false;
                    }
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'$' => {
                // a dollar-quoted string: `$tag$ ... $tag$`
                let rest = &sql[i + 1..];
                let tag_end = rest.find(|ch: char| !(ch.is_alphanumeric() || ch == '_'));
                match tag_end {
                    Some(end)
                        if rest.as_bytes()[end] == b'$' && !rest[..end].starts_with(|ch: char| ch.is_ascii_digit()) =>
                    {
                        let marker = &sql[i..i + end + 2];
                        let body_start = i + end + 2;
                        match sql[body_start..].find(marker) {
                            Some(close) => {
                                i = body_start + close + marker.len();
                                terminated = false;
                                continue;
                            }
                            None => return false,
                        }
                    }
                    _ => terminated = false,
                }
            }
            b';' => terminated = true,
            c if c.is_ascii_whitespace() => {}
            _ => terminated = false,
        }
        i += 1;
    }
    terminated
}

/// What is wrong with `name`, which is no table, if it looks like a misspelled statement: `COMIT;`.
fn misspelled_statement(name: &str, options: &pintaildb_parser::ParserOptions) -> Option<String> {
    let sql = format!("{name};");
    let error = pintaildb_parser::parse_ast_with(&sql, options).err()?;
    let message = format_error(&error, &sql);
    message.contains("Did you mean").then_some(message)
}

/// `ErrorData::Message`: the client added the line the error is at already (`ClientContext::ProcessError`).
pub fn format_error(error: &Error, query: &str) -> String {
    pintaildb::with_error_location(error, query).to_string()
}

/// The user and system CPU seconds this process has used (`getrusage`).
fn cpu_times() -> (f64, f64) {
    #[cfg(unix)]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: `getrusage` writes a `rusage` into the pointer, which points at enough space for one.
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if rc != 0 {
            return (0.0, 0.0);
        }
        // SAFETY: `getrusage` succeeded, so it filled the struct in (it was zeroed before).
        let usage = unsafe { usage.assume_init() };
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        (seconds(usage.ru_utime), seconds(usage.ru_stime))
    }
    #[cfg(not(unix))]
    {
        (0.0, 0.0)
    }
}

/// A command-line option (`CommandLineOption`).
struct CliOption {
    name: &'static str,
    argument_count: usize,
    arguments: &'static str,
    description: &'static str,
}

const fn opt(
    name: &'static str,
    argument_count: usize,
    arguments: &'static str,
    description: &'static str,
) -> CliOption {
    CliOption {
        name,
        argument_count,
        arguments,
        description,
    }
}

const OPTIONS: &[CliOption] = &[
    opt("ascii", 0, "", "set output mode to 'ascii'"),
    opt("bail", 0, "", "stop after hitting an error"),
    opt("batch", 0, "", "force batch I/O"),
    opt("box", 0, "", "set output mode to 'box'"),
    opt("column", 0, "", "set output mode to 'column'"),
    opt("cmd", 1, "COMMAND", "run \"COMMAND\" before reading stdin"),
    opt("csv", 0, "", "set output mode to 'csv'"),
    opt("c", 1, "COMMAND", "run \"COMMAND\" and exit"),
    opt("echo", 0, "", "print commands before execution"),
    opt("f", 1, "FILENAME", "read/process named file and exit"),
    opt("init", 1, "FILENAME", "read/process named file"),
    opt("header", 0, "", "turn headers on"),
    opt("h", 0, "", "show help message"),
    opt("help", 0, "", "show help message"),
    opt("html", 0, "", "set output mode to HTML"),
    opt("interactive", 0, "", "force interactive I/O"),
    opt("json", 0, "", "set output mode to 'json'"),
    opt("jsonlines", 0, "", "set output mode to 'jsonlines'"),
    opt("line", 0, "", "set output mode to 'line'"),
    opt("list", 0, "", "set output mode to 'list'"),
    opt("markdown", 0, "", "set output mode to 'markdown'"),
    opt("newline", 1, "SEP", "set output row separator. Default: '\\n'"),
    opt("no-init", 0, "", "skip processing the init file"),
    opt(
        "no-stdin",
        0,
        "",
        "exit after processing options instead of reading stdin",
    ),
    opt("noheader", 0, "", "turn headers off"),
    opt(
        "nullvalue",
        1,
        "TEXT",
        "set text string for NULL values. Default 'NULL'",
    ),
    opt("quote", 0, "", "set output mode to 'quote'"),
    opt("readonly", 0, "", "open the database read-only"),
    opt("s", 1, "COMMAND", "run \"COMMAND\" and exit"),
    opt("safe", 0, "", "enable safe-mode"),
    opt("separator", 1, "SEP", "set output column separator. Default: '|'"),
    opt(
        "storage-version",
        1,
        "VER",
        "database storage compatibility version to use. Default: 'v0.10.0'",
    ),
    opt("table", 0, "", "set output mode to 'table'"),
    opt("unredacted", 0, "", "allow printing unredacted secrets"),
    opt("unsigned", 0, "", "allow loading of unsigned extensions"),
    opt("version", 0, "", "show PintailDB version"),
];

fn find_option(name: &str) -> Option<&'static CliOption> {
    OPTIONS.iter().find(|o| o.name == name).or_else(|| {
        let dashed = name.replace('_', "-");
        OPTIONS.iter().find(|o| o.name == dashed)
    })
}

/// `ShellState::PrintUsage`.
fn usage(program: &str) -> String {
    let mut text = format!(
        "Usage: {program} [OPTIONS] FILENAME [SQL]\nFILENAME is the name of a PintailDB database. A new database is \
         created\nif the file does not previously exist. Defaults to :memory:.\nOPTIONS include:\n"
    );
    for option in OPTIONS {
        let head = if option.arguments.is_empty() {
            format!("-{}", option.name)
        } else {
            format!("-{} {}", option.name, option.arguments)
        };
        text += &format!("   {head:<22}{}\n", option.description);
    }
    // PintailDB's own, after the shell's options as the C++ baseline prints them
    text += &format!(
        "\n{program} notebook [FILE] opens the notebook web app; '{program} notebook --help' lists its options.\n"
    );
    text
}

fn main() {
    pintaildb_common::alloc::configure();
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    // `pintaildb notebook [FILE]`: the notebook web app; a database file named `notebook` opens as `./notebook`
    if args.get(1).map(String::as_str) == Some("notebook") {
        let name = std::path::Path::new(&args[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        let program = format!("{} notebook", name.unwrap_or_else(|| "pintaildb".into()));
        return pintaildb_notebook::main(std::iter::once(program).chain(args.into_iter().skip(2)));
    }
    let program = args.first().cloned().unwrap_or_else(|| "pintaildb".into());
    let mut shell = Shell::new(program.clone());
    let mut read_stdin = true;
    let mut run_init = true;
    let mut init_file: Option<String> = None;
    let mut extra_commands = Vec::new();
    let mut calls: Vec<(&'static CliOption, Vec<String>)> = Vec::new();
    let mut i = 1;
    // the first pass: the database, and the options needed before it is opened
    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') {
            if shell.db_filename.is_empty() {
                shell.db_filename = arg.clone();
            } else {
                read_stdin = false;
                shell.stdin_is_interactive = false;
                extra_commands.push(arg.clone());
            }
            i += 1;
            continue;
        }
        let mut name = &arg[1..];
        if let Some(rest) = name.strip_prefix('-') {
            name = rest;
        }
        let Some(option) = find_option(name) else {
            let names: Vec<String> = OPTIONS.iter().map(|o| format!("-{}", o.name)).collect();
            let candidates = pintaildb_common::string_util::candidates_error_message(&names, arg, "Did you mean");
            shell.print_error(&format!(
                "Invalid Input Error: Unrecognized option '{arg}'{candidates}\nRun '{program} -help' for a list of \
                 options.\n"
            ));
            return 1;
        };
        let mut arguments = vec![option.name.to_string()];
        for index in 0..option.argument_count {
            if i + 1 >= args.len() {
                shell.print_error(&format!(
                    "Missing Argument Error: Argument '-{}' needs {} arguments, but got {index}\nOPTION:\n  -{} {}    \
                     {}\n\nRun '{program} -help' for a list of options.\n",
                    option.name, option.argument_count, option.name, option.arguments, option.description
                ));
                return 1;
            }
            i += 1;
            arguments.push(args[i].clone());
        }
        // the pre-init callbacks
        match option.name {
            "c" | "s" | "f" | "h" | "help" | "batch" => shell.stdin_is_interactive = false,
            "init" => init_file = Some(arguments[1].clone()),
            "no-init" => run_init = false,
            "readonly" => shell.read_only = true,
            "safe" => shell.safe_mode = true,
            "unsigned" => shell.allow_unsigned = true,
            // `SetStorageVersion`
            "storage-version" => {
                let version = &arguments[1];
                if pintaildb_common::storage_version::StorageVersion::from_name(version).is_none() {
                    let candidates = pintaildb_common::storage_version::StorageVersion::candidates().join(", ");
                    shell.eprint(&format!(
                        "{program}: Error: unknown argument ({version}) for '-storage-version': Invalid Input Error: \
                         The version string '{version}' is not a known PintailDB version, valid options are: \
                         {candidates}\n"
                    ));
                    // `MetadataResult::EXIT` from a pre-init option ends the shell successfully
                    return 0;
                }
                shell.storage_version = Some(version.clone());
            }
            _ => {}
        }
        if matches!(option.name, "h" | "help") {
            print!("{}", usage(&program));
            return 0;
        }
        calls.push((option, arguments));
        i += 1;
    }
    if shell.db_filename.is_empty() {
        shell.db_filename = ":memory:".to_string();
    }
    if let Err(error) = shell.open_db() {
        shell.print_error(&error.to_string());
        return 1;
    }
    // the init file
    if run_init {
        let (path, explicit) = match &init_file {
            Some(file) => (file.clone(), true),
            None => match std::env::var("HOME") {
                Ok(home) => (format!("{home}/.pintaildbrc"), false),
                Err(_) => (String::new(), false),
            },
        };
        if !path.is_empty() {
            let mode = InputMode::PintaildbRc;
            let outcome = if explicit && File::open(&path).is_err() {
                shell.print_error(&format!("IO Error: Failed to open file \"{path}\""));
                InputOutcome { errors: 1, exit: false }
            } else {
                shell.process_file(&path, mode)
            };
            if outcome.errors > 0 && shell.bail != Bail::DontBail {
                if explicit || File::open(&path).is_ok() {
                    shell.print_error(&format!(
                        "Encountered errors while executing init file \"{path}\". Exiting."
                    ));
                }
                return 1;
            }
        }
    }
    // the last command, after which the shell exits if it is a `-c` or `-s` and no more SQL follows the options
    let last_command = calls
        .iter()
        .rposition(|(option, _)| matches!(option.name, "cmd" | "c" | "s" | "f"))
        .filter(|&at| matches!(calls[at].0.name, "c" | "s") && extra_commands.is_empty());
    // the second pass: the options that override the init file
    for (index, (option, arguments)) in calls.iter().enumerate() {
        let arg = arguments.get(1).map(String::as_str).unwrap_or("");
        match option.name {
            "ascii" => {
                shell.mode = RenderMode::Ascii;
                shell.col_separator = SEP_UNIT.into();
                shell.row_separator = SEP_RECORD.into();
            }
            "csv" => {
                shell.mode = RenderMode::Csv;
                shell.col_separator = SEP_COMMA.into();
            }
            "box" => shell.mode = RenderMode::Box,
            "column" => shell.mode = RenderMode::Column,
            "html" => shell.mode = RenderMode::Html,
            "json" => shell.mode = RenderMode::Json,
            "jsonlines" => shell.mode = RenderMode::JsonLines,
            "line" => shell.mode = RenderMode::Line,
            "list" => shell.mode = RenderMode::List,
            "markdown" => shell.mode = RenderMode::Markdown,
            "quote" => shell.mode = RenderMode::Quote,
            "table" => shell.mode = RenderMode::Table,
            "bail" => shell.bail = Bail::Bail,
            "batch" => shell.stdin_is_interactive = false,
            "interactive" => shell.stdin_is_interactive = true,
            "echo" => shell.echo = true,
            "header" => shell.show_header = true,
            "noheader" => shell.show_header = false,
            "nullvalue" => shell.null_value = arg.to_string(),
            "separator" => shell.col_separator = commands::resolve_backslashes(arg),
            "newline" => shell.row_separator = commands::resolve_backslashes(arg),
            "no-stdin" => read_stdin = false,
            "version" => {
                println!("{}", Shell::version());
                return 0;
            }
            "cmd" | "c" | "s" => {
                if option.name != "cmd" {
                    read_stdin = false;
                }
                let bail = match shell.bail {
                    Bail::Automatic => true,
                    other => other == Bail::Bail,
                };
                if shell.run_initial_command(arg, bail, last_command == Some(index)) != 0 {
                    return 1;
                }
            }
            "f" => {
                read_stdin = false;
                let outcome = shell.process_file(arg, InputMode::File);
                if outcome.errors > 0 {
                    return 1;
                }
                if outcome.exit {
                    return 0;
                }
            }
            _ => {}
        }
    }
    if !read_stdin {
        for (index, command) in extra_commands.iter().enumerate() {
            if command.starts_with('.') {
                match commands::do_meta_command(&mut shell, command) {
                    MetaOutcome::Exit => return 0,
                    MetaOutcome::Error => return 1,
                    MetaOutcome::Ok => {}
                }
            } else if !shell.execute_sql_then(command, index + 1 == extra_commands.len()) {
                return 1;
            }
        }
        shell.flush();
        return 0;
    }
    let outcome = if shell.stdin_is_interactive {
        print!(
            "{}",
            startup::startup_text(shell.startup_text, &Shell::version(), shell.shows_bird())
        );
        shell.at_prompt = true;
        shell.open_gpu_ahead();
        match Interactive::new(shell.highlighter.clone()) {
            Some(mut editor) => {
                if std::io::stdin().is_terminal() {
                    shell.interrupts.listen();
                }
                shell.process_input(&mut editor, InputMode::Standard)
            }
            None => shell.process_input(&mut ReaderInput(std::io::stdin().lock()), InputMode::Standard),
        }
    } else {
        shell.process_input(&mut ReaderInput(std::io::stdin().lock()), InputMode::Standard)
    };
    shell.flush();
    i32::from(outcome.errors > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_end_at_a_semicolon_outside_quotes_and_comments() {
        assert!(sql_is_complete("select 1;"));
        assert!(sql_is_complete("select 1; -- done"));
        assert!(!sql_is_complete("select ';"));
        assert!(!sql_is_complete("select 1 /* ; */"));
        assert!(!sql_is_complete("select $$ ; "));
        assert!(sql_is_complete("select $x$ ; $x$;"));
        assert!(!sql_is_complete("select 1"));
    }

    #[test]
    fn whitespace_and_comments_are_blank() {
        assert!(all_whitespace("  -- a comment"));
        assert!(all_whitespace("/* x */ "));
        assert!(!all_whitespace("/* open"));
        assert!(!all_whitespace("select"));
    }

    #[test]
    fn integers_take_size_suffixes() {
        assert_eq!(string_to_int("42"), 42);
        assert_eq!(string_to_int("-7"), -7);
        assert_eq!(string_to_int("0x10"), 16);
        assert_eq!(string_to_int("2k"), 2000);
        assert_eq!(string_to_int("1KiB"), 1024);
    }

    #[test]
    fn errors_point_at_their_position() {
        let error = Error::new(pintaildb::ErrorKind::Parser, "syntax error at or near \"inser\"").with_position(0);
        assert_eq!(
            format_error(&error, "inser into t;"),
            "Parser Error: syntax error at or near \"inser\"\n\nLINE 1: inser into t;\n        ^"
        );
        let error = Error::new(pintaildb::ErrorKind::Parser, "x").with_position(9);
        assert_eq!(
            format_error(&error, "select 1\nfrom t"),
            "Parser Error: x\n\nLINE 2: from t\n        ^"
        );
    }

    #[test]
    fn a_describe_names_its_table() {
        let statement = |sql: &str| pintaildb_parser::parse_ast(sql).unwrap().remove(0);
        assert_eq!(describe_table_name(&statement("DESCRIBE t")), Some("t".to_string()));
        assert_eq!(
            describe_table_name(&statement("DESCRIBE SELECT * FROM tbl")),
            Some("tbl".to_string())
        );
        assert_eq!(describe_table_name(&statement("SELECT 1")), None);
    }
}
