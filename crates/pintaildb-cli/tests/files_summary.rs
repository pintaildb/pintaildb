//! `.files` and `.summary`.

use std::process::Command;

fn run(folder: &std::path::Path, commands: &[&str]) -> (String, String) {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"));
    shell.current_dir(folder).args(["-no-init", "-csv"]);
    for command in commands {
        shell.args(["-c", command]);
    }
    let output = shell.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    (text(&output.stdout), text(&output.stderr))
}

#[test]
fn files_shows_the_columns_that_differ_and_summary_reads_them_together() {
    let folder = std::env::temp_dir().join(format!("pintaildb-cli-files-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let (_, errors) = run(
        &folder,
        &[
            "COPY (SELECT 1 AS a, NULL::INTEGER AS b) TO 'one.parquet'",
            "COPY (SELECT 2 AS a, 'x' AS b) TO 'two.parquet'",
        ],
    );
    assert_eq!(errors, "");

    let (output, errors) = run(&folder, &[".files *.parquet"]);
    assert_eq!(errors, "");
    assert_eq!(
        output,
        "2 files\n\
         column_name,column_type,files,first_file,last_file\n\
         b,INTEGER,1,one.parquet,one.parquet\n\
         b,VARCHAR,1,two.parquet,two.parquet\n\
         To read them together: FROM read_parquet('*.parquet', union_by_name = true);\n"
    );

    let (output, errors) = run(&folder, &[".files one.*"]);
    assert_eq!(errors, "");
    assert_eq!(output, "1 file, all with the same 2 columns\n");

    let (output, errors) = run(&folder, &[".summary *.parquet"]);
    assert_eq!(errors, "");
    assert!(
        output.starts_with("column_name,column_type,count,null_percentage,min,max\na,INTEGER,2,"),
        "{output}"
    );

    let (output, errors) = run(&folder, &["CREATE TABLE t AS SELECT 7 AS n", ".summary t"]);
    assert_eq!(errors, "");
    assert!(output.contains("\nn,INTEGER,1,"), "{output}");

    let (_, errors) = run(&folder, &[".files *.nothing"]);
    assert!(errors.contains("No files match"), "{errors}");

    // with file access blocked, neither command names or reads a file
    for command in [".files *.parquet", ".files nothing*", ".summary one.parquet"] {
        let (output, errors) = run(&folder, &["SET enable_external_access = false", command]);
        assert!(errors.contains("Permission Error"), "{command}: {output}{errors}");
        assert!(
            !output.contains("parquet") && !errors.contains("No files match"),
            "{command}: {output}{errors}"
        );
    }

    std::fs::remove_dir_all(&folder).unwrap();
}
