//! The shell opens the GPU in the background at its prompt: programs it starts meanwhile, and leaving it, work as ever. Where
//! it opens none, as on Linux, this holds trivially.

use std::io::Write;
use std::process::{Command, Output, Stdio};

/// What the shell does with `input` typed at its prompt, for the database at `file`.
fn at_the_prompt(file: &std::path::Path, input: &str) -> Output {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-interactive"])
        .arg(file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shell.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    shell.wait_with_output().unwrap()
}

#[test]
fn programs_start_and_the_shell_ends_while_the_gpu_opens() {
    let directory = std::env::temp_dir().join(format!("pintail-gpu-ahead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("large.db");
    let made = at_the_prompt(&file, "CREATE TABLE t AS SELECT 42 AS i;\n");
    assert!(made.status.success(), "{made:?}");
    // as large as one worth the GPU, which only its length tells
    let large = std::fs::File::options().write(true).open(&file).unwrap();
    large.set_len(300 << 20).unwrap();
    drop(large);
    for round in 0..20 {
        let output = at_the_prompt(&file, ".shell echo started\nSELECT i + 1 AS shown FROM t;\n");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "round {round}: {output:?}");
        assert!(
            text.contains("started") && text.contains("43"),
            "round {round}: {output:?}"
        );
        let output = at_the_prompt(&file, ".quit\n");
        assert!(output.status.success(), "round {round}: {output:?}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
