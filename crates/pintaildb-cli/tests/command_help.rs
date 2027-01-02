//! `.help` and the help a dot command prints after a bad option (`ShellState::PrintHelp`).

use std::io::Write;
use std::process::{Command, Stdio};

fn run(input: &str, no_color: bool) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pintaildb"));
    if no_color {
        command.env("NO_COLOR", "1");
    } else {
        command.env_remove("NO_COLOR");
    }
    let mut shell = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shell.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = shell.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    String::from_utf8(output.stdout).unwrap()
}

/// The commands that the shell knows but that do nothing yet. One that is made to work goes from here.
const WITHOUT_EFFECT: [&str; 14] = [
    "auto_format",
    "binary",
    "connect_command",
    "manual",
    "maxbytes",
    "maxcellwidth",
    "multiline",
    "progress_bar",
    "read_line_version",
    "render_errors",
    "serve_command",
    "singleline",
    "ui_command",
    "web",
];

#[test]
fn a_script_with_a_command_without_effect_runs() {
    assert_eq!(
        run(
            ".binary on\n.render_errors on\n.progress_bar --clear\n.print done\n",
            true
        ),
        "done\n"
    );
    // not with .help --all either
    let help = run(".help --all\n", true);
    for name in WITHOUT_EFFECT {
        assert!(!help.contains(&format!("\n.{name} ")), "{name}: {help}");
    }
}

#[test]
fn help_piped_has_no_colors() {
    assert_eq!(
        run(".help once\n", false),
        ".once ?FILE?    Output for the next SQL command only to FILE\n\
         \x20 If FILE begins with '|' then open as a pipe\n\
         \x20   --bom       Put a UTF8 byte-order mark at the beginning\n\
         \x20   -e          Send output to the system text editor\n\
         \x20   -x          Send output as CSV to a spreadsheet (same as \".excel\")\n"
    );
}

#[test]
fn a_bad_option_prints_the_command_help() {
    assert_eq!(
        run(".once -q\n.output a b\n", true),
        "ERROR: unknown option: \"-q\".  Usage:\n\
         .once ?FILE?    Output for the next SQL command only to FILE\n\
         \x20 If FILE begins with '|' then open as a pipe\n\
         \x20   --bom       Put a UTF8 byte-order mark at the beginning\n\
         \x20   -e          Send output to the system text editor\n\
         \x20   -x          Send output as CSV to a spreadsheet (same as \".excel\")\n\
         ERROR: extra parameter: \"b\".  Usage:\n\
         .output ?FILE?    Send output to FILE or stdout if FILE is omitted\n\
         \x20 If FILE begins with '|' then open as a pipe\n\
         \x20   --bom         Put a UTF8 byte-order mark at the beginning\n\
         \x20   -e            Send output to the system text editor\n\
         \x20   -x            Send output as CSV to a spreadsheet (same as \".excel\")\n"
    );
    let import = run(".import onlyfile\n", true);
    assert!(
        import.starts_with(
            "ERROR: missing TABLE argument. Usage:\n\
             .import FILE TABLE           Import data from FILE into TABLE\n\
             \x20 Options:\n\
             \x20   --csv                    Import data from CSV (read_csv)\n"
        ),
        "{import}"
    );
}

#[test]
fn help_without_a_pattern_lists_every_command_once() {
    let help = run(".help\n.help nosuch\n.help h?ghlight_m\n", true);
    assert!(help.starts_with(".about     "), "{help}");
    // deprecated commands and those without help text (.indices) are left out
    assert!(!help.contains(".indices") && !help.contains(".keyword"), "{help}");
    // and those that do nothing yet
    for name in WITHOUT_EFFECT {
        assert!(!help.contains(&format!("\n.{name} ")), "{name}: {help}");
    }
    assert!(
        help.ends_with(
            "\nRun .help --all for extended information\nRun .help shortcuts for keyboard shortcuts\n\
             Nothing matches 'nosuch'\n\
             .highlight_mode mixed|dark|light    Toggle the highlight mode to dark or light mode\n"
        ),
        "{help}"
    );
}

#[test]
fn help_shortcuts_lists_the_keys_by_category() {
    let shortcuts = run(".help shortcuts\n", true);
    assert!(
        shortcuts.starts_with(
            "Control\n  Enter / Ctrl+J / Ctrl+G  Submit input, or add a line to an unfinished statement\n"
        ),
        "{shortcuts}"
    );
    assert!(
        shortcuts.contains(
            "  Ctrl+Z                   Suspend shell\n  Tab                      Auto-complete\n\nEditing\n"
        ),
        "{shortcuts}"
    );
    assert!(
        shortcuts.ends_with(
            "\n\nHistory\n  Ctrl+P / Up              Previous history entry\n  \
             Ctrl+N / Down            Next history entry\n  \
             Ctrl+R                   Reverse search history\n  \
             Ctrl+S                   Forward search history\n  \
             Ctrl+Up                  Jump to first history entry\n  \
             Ctrl+Down                Jump to last history entry\n  \
             Right / End              Take over the grey suggestion (at the end of the input)\n  \
             Alt+Right / Alt+F        Take over one word of the grey suggestion\n"
        ),
        "{shortcuts}"
    );
    // no color codes in a pipe
    assert!(run(".help SHORTCUTS\n", false).starts_with("Control\n"));
}
