//! `.excel` and `.once -e`: the next result goes to a temporary file, which is opened with `open` (macOS) or
//! `xdg-open`. A stand-in for those on PATH keeps a copy of what it is given instead of starting a program.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn excel_opens_the_next_result_as_csv() {
    let directory = std::env::temp_dir().join(format!("pintail-excel-output-{}", std::process::id()));
    let (bin, temp, opened) = (directory.join("bin"), directory.join("tmp"), directory.join("opened"));
    for folder in [&bin, &temp, &opened] {
        std::fs::create_dir_all(folder).unwrap();
    }
    // each file it is given is kept as opened/N.EXT, N counting from 0
    let opener = format!(
        "#!/bin/sh\nn=$(ls '{dir}' | wc -l | tr -d ' ')\ncp \"$1\" '{dir}'/$n.\"${{1##*.}}\"\n",
        dir = opened.display()
    );
    for name in ["open", "xdg-open"] {
        let path = bin.join(name);
        std::fs::write(&path, &opener).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .env("PATH", path)
        .env("TMP", &temp)
        .env("NO_COLOR", "1")
        .env_remove("TEMP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shell
        .stdin
        .take()
        .unwrap()
        .write_all(
            b".mode box\n.excel\nSELECT 1 AS a, 'x,y' AS b, NULL AS c UNION ALL SELECT 2, 'q\"r', 3.5;\n\
              .mode\n.once -e\nSELECT 'edit' AS e;\n.excel -x\n",
        )
        .unwrap();
    let output = shell.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();

    // the result went to the file, not to stdout, and the mode came back afterwards
    assert_eq!(
        stdout,
        "current output mode: box\nERROR: unknown option: \"-x\".  Usage:\n\
         .excel     Display the output of next command in spreadsheet\n  \
         --bom    Put a UTF8 byte-order mark on intermediate file\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(opened.join("0.csv")).unwrap(),
        "a,b,c\r\n1,\"x,y\",NULL\r\n2,\"q\"\"r\",3.5\r\n"
    );
    let text = std::fs::read_to_string(opened.join("1.txt")).unwrap();
    assert!(text.contains("│ edit │"), "{text}");
    // the temporary files are gone once the shell has exited
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);

    std::fs::remove_dir_all(&directory).unwrap();
}
