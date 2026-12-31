//! What the shell prints when it starts (`.startup_text`), where its output is not a terminal: never the bird.

use std::io::Write;
use std::process::{Command, Stdio};

fn run(args: &[&str], input: &str) -> String {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(args)
        .env_remove("NO_COLOR")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // a shell that reads no input may be gone already
    let _ = shell.stdin.take().unwrap().write_all(input.as_bytes());
    let output = shell.wait_with_output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn only_an_interactive_start_has_a_text() {
    let one = "1\n";
    assert_eq!(run(&["-no-init", "-list", "-noheader"], "SELECT 1;\n"), one);
    assert_eq!(run(&["-no-init", "-list", "-noheader", "-batch"], "SELECT 1;\n"), one);
    assert_eq!(run(&["-no-init", "-list", "-noheader", "-c", "SELECT 1"], ""), one);
    assert_eq!(run(&["-no-init", "-no-stdin"], ""), "");
}

#[test]
fn an_interactive_start_into_a_pipe_has_no_bird() {
    let text = run(&["-no-init", "-interactive"], ".quit\n");
    assert!(text.contains("Enter \".help\" for usage hints."), "{text}");
    assert!(!text.contains(['▀', '▄', '█', '\x1b']), "{text}");
}

#[test]
fn the_init_file_picks_the_text() {
    let dir = std::env::temp_dir().join(format!("pintaildb-startup-text-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let init = dir.join("init");
    let start = |setting: &str| {
        std::fs::write(&init, format!(".startup_text {setting}\n")).unwrap();
        run(&["-init", init.to_str().unwrap(), "-interactive"], ".quit\n")
    };
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let (all, short, none) = (start("all"), start("version"), start("none"));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(all.contains(version) && all.contains("usage hints"), "{all}");
    assert!(short.contains(version) && !short.contains("usage hints"), "{short}");
    assert!(!none.contains(version) && !none.contains("usage hints"), "{none}");
}
