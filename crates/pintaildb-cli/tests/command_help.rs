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

#[test]
fn help_for_one_command_lists_its_options_in_color() {
    // the command name is a keyword (green), the usage and the options string constants (yellow),
    // even when stdout is not a terminal
    assert_eq!(
        run(".help once\n", false),
        "\x1b[32m.once\x1b[00m\x1b[33m ?FILE?\x1b[00m    Output for the next SQL command only to FILE\n\
         \x20 If FILE begins with '|' then open as a pipe\n\
         \x1b[33m    --bom\x1b[00m       Put a UTF8 byte-order mark at the beginning\n\
         \x1b[33m    -e\x1b[00m          Send output to the system text editor\n\
         \x1b[33m    -x\x1b[00m          Send output as CSV to a spreadsheet (same as \".excel\")\n"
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
        shortcuts.starts_with("Control\n  Enter / Ctrl+J           Submit input\n"),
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
             Ctrl+Down                Jump to last history entry\n"
        ),
        "{shortcuts}"
    );
    // the category is a keyword (green)
    assert!(run(".help SHORTCUTS\n", false).starts_with("\x1b[32mControl\x1b[00m\n"));
}
