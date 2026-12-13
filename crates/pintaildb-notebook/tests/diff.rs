//! `pintaildb notebook diff`: two notebooks compared cell by cell, its exit codes, and the seven arguments of a git
//! diff driver.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pintail-notebook-diff-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, notebook: serde_json::Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, notebook.to_string()).unwrap();
    path.display().to_string()
}

fn diff(args: &[&str]) -> i32 {
    pintaildb_notebook::main(
        ["pintaildb-notebook", "diff", "--color", "never"]
            .into_iter()
            .chain(args.iter().copied())
            .map(String::from),
    )
}

#[test]
fn exit_codes_are_those_of_diff() {
    let dir = temp_dir();
    // the format before, a source as one string, and this one, a source as lines, are the same notebook
    let old = write(
        &dir,
        "old.pnb",
        serde_json::json!({ "format": "pintaildb-notebook/1", "cells": [{ "id": "a", "kind": "sql", "source": "SELECT 1\nFROM t" }] }),
    );
    let same = write(
        &dir,
        "same.pnb",
        serde_json::json!({ "format": "pintaildb-notebook/2", "cells": [{ "id": "a", "kind": "sql", "source": ["SELECT 1", "FROM t"] }] }),
    );
    let new = write(
        &dir,
        "new.pnb",
        serde_json::json!({ "format": "pintaildb-notebook/2", "cells": [{ "id": "a", "kind": "sql", "source": ["SELECT 2", "FROM t"] }] }),
    );
    assert_eq!(diff(&[&old, &same]), 0);
    assert_eq!(diff(&[&old, &new]), 1);
    assert_eq!(diff(&[&old, dir.join("missing.pnb").to_str().unwrap()]), 2);
    let bad = write(&dir, "bad.pnb", serde_json::json!({ "format": "other/9", "cells": [] }));
    assert_eq!(diff(&[&old, &bad]), 2);
    // as git's diff driver: the file a commit adds is compared with /dev/null, and the exit code is 0
    assert_eq!(diff(&["n.pnb", "/dev/null", ".", ".", &new, "abc", "100644"]), 0);
    assert_eq!(diff(&["n.pnb", &old, "abc", "100644", &new, "def", "100644"]), 0);
}
