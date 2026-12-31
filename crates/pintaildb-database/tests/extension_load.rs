//! `LOAD 'file.pintaildb_extension'`: the demo extension (`extensions/demo`) loaded from its library, the checks
//! that come before any of its code runs, and each kind of thing it adds.

use pintaildb_database::{ClientContext, DatabaseInstance};
use pintaildb_extension_abi::footer::Footer;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The demo's library, which cargo builds next to this test as a dependency of it; none while a build has removed it.
fn demo_library() -> Option<PathBuf> {
    let deps = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let (prefix, suffix) = (std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
    let wanted = format!("{prefix}pintaildb_ext_demo");
    std::fs::read_dir(&deps)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(&wanted) && name.ends_with(suffix)
        })
        .max_by_key(|path| path.metadata().and_then(|m| m.modified()).ok())
}

/// The bytes of the demo's library, read once for all the tests of this process. The file has no hash in its name,
/// so every build of the demo writes it, those of other checkouts that share the target directory too: it is read
/// only once it has not changed for a while, and is the same before and after the read, so that a build linking it
/// meanwhile is not read half written.
fn demo_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let state = |path: &Path| {
            let metadata = path.metadata().ok()?;
            Some((metadata.len(), metadata.modified().ok()?))
        };
        for _ in 0..300 {
            if let Some(path) = demo_library()
                && let Some(before) = state(&path)
                && before
                    .1
                    .elapsed()
                    .is_ok_and(|age| age >= std::time::Duration::from_secs(2))
                && let Ok(bytes) = std::fs::read(&path)
                && state(&path) == Some(before)
                && bytes.len() as u64 == before.0
            {
                return bytes;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let deps = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        panic!(
            "the demo's library in {} was missing or changing for a minute",
            deps.display()
        )
    })
}

/// A scratch directory of this test.
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pintail-extension-load-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The demo's library with `footer` after it.
fn extension_file(dir: &Path, file: &str, footer: Option<Footer>) -> PathBuf {
    let path = dir.join(file);
    let mut bytes = demo_bytes().to_vec();
    if let Some(footer) = footer {
        bytes.extend_from_slice(&footer.encode().unwrap());
    }
    std::fs::write(&path, bytes).unwrap();
    path
}

fn demo_file(dir: &Path) -> PathBuf {
    extension_file(dir, "demo.pintaildb_extension", Some(Footer::new("demo", "1.0.0")))
}

fn connect(allow_unsigned: bool) -> ClientContext {
    let mut context = ClientContext::new(DatabaseInstance::new());
    if allow_unsigned {
        context.query("SET allow_unsigned_extensions = true").unwrap();
    }
    context
}

fn load(context: &mut ClientContext, path: &Path) -> pintaildb_common::Result<()> {
    context.query(&format!("LOAD '{}'", path.display())).map(|_| ())
}

fn text(context: &mut ClientContext, sql: &str) -> String {
    let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap_or_else(|_| "NULL".into()))
        .collect::<Vec<_>>()
        .join(",")
}

fn error(context: &mut ClientContext, sql: &str) -> String {
    match context.query(sql) {
        Ok(_) => panic!("{sql} did not fail"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn load_and_call() {
    let dir = scratch("call");
    let path = demo_file(&dir);
    let mut context = connect(true);
    load(&mut context, &path).unwrap();
    // a second LOAD of the file does nothing
    load(&mut context, &path).unwrap();
    assert_eq!(text(&mut context, "SELECT demo_add(2, 40)"), "42");
    assert_eq!(text(&mut context, "SELECT demo_hello('world')"), "Hello, world!");
    assert_eq!(text(&mut context, "SELECT demo_hello(NULL) IS NULL"), "true");
    // the bind reads the setting the extension added
    context.query("SET demo_greeting = 'Hi'").unwrap();
    assert_eq!(text(&mut context, "SELECT current_setting('demo_greeting')"), "Hi");
    assert_eq!(
        text(&mut context, "SELECT demo_hello(s) FROM (VALUES ('a'), ('b')) t(s)"),
        "Hi, a!,Hi, b!"
    );
    let loaded = context.query("SELECT 1").map(|_| ()).and(Ok(()));
    assert!(loaded.is_ok());
}

#[test]
fn errors_and_panics_are_query_errors() {
    let dir = scratch("errors");
    let mut context = connect(true);
    load(&mut context, &demo_file(&dir)).unwrap();
    assert!(error(&mut context, "SELECT demo_error('boom')").contains("boom"));
    let panicked = error(&mut context, "SELECT demo_panic(1)");
    assert!(
        panicked.contains("the extension panicked: demo_panic was called"),
        "{panicked}"
    );
    assert!(error(&mut context, "SELECT demo_add(9223372036854775807, 1)").contains("Overflow"));
    // the database goes on
    assert_eq!(text(&mut context, "SELECT demo_add(1, 1)"), "2");
}

#[test]
fn table_functions_and_aggregates() {
    let dir = scratch("table");
    let mut context = connect(true);
    load(&mut context, &demo_file(&dir)).unwrap();
    assert_eq!(text(&mut context, "SELECT i FROM demo_range(10, step := 3)"), "0,3,6,9");
    assert_eq!(text(&mut context, "SELECT label FROM demo_range(2)"), "row 0,row 1");
    assert_eq!(
        text(&mut context, "SELECT sum(square) FROM demo_range(5000)"),
        "41654167500"
    );
    assert_eq!(text(&mut context, "SELECT count(*) FROM demo_range(5000)"), "5000");
    assert!(error(&mut context, "SELECT * FROM demo_range(5, step := 0)").contains("step must be positive"));
    assert_eq!(
        text(
            &mut context,
            "SELECT demo_product(x) FROM (VALUES (2.0), (3.0), (NULL), (4.0)) t(x)"
        ),
        "24.0"
    );
    assert_eq!(
        text(
            &mut context,
            "SELECT demo_product(x) IS NULL FROM (VALUES (NULL::DOUBLE)) t(x)"
        ),
        "true"
    );
    assert_eq!(
        text(
            &mut context,
            "SELECT demo_product(x) FROM (SELECT range % 3 g, (range % 2 + 1)::DOUBLE x FROM range(30)) GROUP BY g \
             ORDER BY g"
        ),
        "32.0,32.0,32.0"
    );
}

/// COPY TO and FROM in the extension's format keep every type, the nested ones too.
#[test]
fn copy_round_trip() {
    let dir = scratch("copy");
    let mut context = connect(true);
    load(&mut context, &demo_file(&dir)).unwrap();
    let file = dir.join("all.demo_bin");
    let big = dir.join("big.demo_bin");
    for sql in [
        "CREATE TABLE a AS SELECT * FROM test_all_types()".to_string(),
        format!("COPY a TO '{}' (FORMAT demo_bin)", file.display()),
        "CREATE TABLE b AS SELECT * FROM a LIMIT 0".to_string(),
        format!("COPY b FROM '{}' (FORMAT demo_bin)", file.display()),
        "CREATE TABLE big AS SELECT range i, [range, NULL] l, {'s': range::VARCHAR || repeat('x', 20)} st, \
         [range::VARCHAR, NULL]::VARCHAR[2] arr FROM range(5000)"
            .to_string(),
        format!("COPY big TO '{}' (FORMAT demo_bin)", big.display()),
    ] {
        context.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(text(&mut context, "SELECT count(*) FROM b"), "3");
    assert_eq!(
        text(&mut context, "SELECT count(*) FROM (FROM a EXCEPT ALL FROM b)"),
        "0"
    );
    assert_eq!(
        text(&mut context, "SELECT count(*) FROM (FROM b EXCEPT ALL FROM a)"),
        "0"
    );
    // read_demo_bin, and the replacement scan of a name ending in .demo_bin
    let read = format!(
        "SELECT count(*) FROM (FROM big EXCEPT ALL FROM read_demo_bin('{}'))",
        big.display()
    );
    assert_eq!(text(&mut context, &read), "0");
    let replaced = format!("SELECT count(*) FROM (FROM a EXCEPT ALL FROM '{}')", file.display());
    assert_eq!(text(&mut context, &replaced), "0");
    let bad = format!("COPY a TO '{}' (FORMAT demo_bin, nonsense 1)", file.display());
    assert!(error(&mut context, &bad).contains("nonsense"));
}

/// The footer is checked before any code of the file runs.
#[test]
fn refused_files() {
    let dir = scratch("refused");
    let mut context = connect(true);
    let refuse = |context: &mut ClientContext, path: &Path, why: &str| {
        let error = load(context, path).unwrap_err().to_string();
        assert!(error.contains(why), "{}: {error}", path.display());
    };
    let mut other_abi = Footer::new("demo", "1.0.0");
    other_abi.abi_version = pintaildb_extension_abi::abi_version(pintaildb_extension_abi::ABI_VERSION_MAJOR + 1, 0);
    refuse(
        &mut context,
        &extension_file(&dir, "abi.pintaildb_extension", Some(other_abi)),
        "ABI",
    );
    let mut newer_minor = Footer::new("demo", "1.0.0");
    newer_minor.abi_version = pintaildb_extension_abi::abi_version(
        pintaildb_extension_abi::ABI_VERSION_MAJOR,
        pintaildb_extension_abi::ABI_VERSION_MINOR + 1,
    );
    refuse(
        &mut context,
        &extension_file(&dir, "minor.pintaildb_extension", Some(newer_minor)),
        "ABI",
    );
    let mut platform = Footer::new("demo", "1.0.0");
    platform.platform = "plan9_mips".into();
    refuse(
        &mut context,
        &extension_file(&dir, "platform.pintaildb_extension", Some(platform)),
        "plan9_mips",
    );
    refuse(
        &mut context,
        &extension_file(&dir, "bare.pintaildb_extension", None),
        "footer",
    );
    let mut signed = Footer::new("demo", "1.0.0");
    signed.signature[0] = 1;
    refuse(
        &mut context,
        &extension_file(&dir, "signed.pintaildb_extension", Some(signed)),
        "signature",
    );
    let renamed = Footer::new("other", "1.0.0");
    refuse(
        &mut context,
        &extension_file(&dir, "other.pintaildb_extension", Some(renamed)),
        "other",
    );
    refuse(&mut context, &dir.join("missing.pintaildb_extension"), "not found");
    // none of them added anything
    assert!(error(&mut context, "SELECT demo_add(1, 2)").contains("demo_add"));

    // unsigned files need allow_unsigned_extensions
    let path = demo_file(&dir);
    let mut strict = connect(false);
    refuse(&mut strict, &path, "allow_unsigned_extensions");
    // and nothing loads with external access off
    let mut closed = connect(true);
    closed.query("SET enable_external_access = false").unwrap();
    refuse(&mut closed, &path, "disabled through configuration");
}

/// The demo, signed with `key`.
fn signed_demo(dir: &Path, file: &str, key: &pintaildb_ext_host::signing::SigningKey) -> PathBuf {
    let path = demo_file(dir);
    let mut bytes = std::fs::read(&path).unwrap();
    pintaildb_ext_host::signing::sign(&mut bytes, key).unwrap();
    let signed = dir.join(file);
    std::fs::write(&signed, bytes).unwrap();
    signed
}

fn new_key() -> pintaildb_ext_host::signing::SigningKey {
    pintaildb_ext_host::signing::SigningKey::from_pem(&pintaildb_ext_host::signing::generate_key().unwrap()).unwrap()
}

#[test]
fn signed_extensions() {
    use pintaildb_ext_host::signing::key_to_text;
    let dir = scratch("signed");
    let key = new_key();
    let hex = key_to_text(&key.public_key());

    // signed by a key that is not trusted: refused, with the key named
    let signed = signed_demo(&dir, "signed.pintaildb_extension", &key);
    let mut strict = connect(false);
    let refused = load(&mut strict, &signed).unwrap_err().to_string();
    assert!(
        refused.contains(&hex) && refused.contains("trusted_extension_keys"),
        "{refused}"
    );

    // trusted: it loads without allow_unsigned_extensions, from a copy of what was checked
    strict
        .query(&format!("SET trusted_extension_keys = ['{}']", hex.to_uppercase()))
        .unwrap();
    assert_eq!(
        text(&mut strict, "SELECT current_setting('trusted_extension_keys')::VARCHAR"),
        format!("[{hex}]")
    );
    load(&mut strict, &signed).unwrap();
    assert_eq!(text(&mut strict, "SELECT demo_add(40, 2)"), "42");
    // an unsigned file still needs allow_unsigned_extensions
    let unsigned = demo_file(&scratch("signed-unsigned"));
    assert!(
        load(&mut connect_trusting(&hex), &unsigned)
            .unwrap_err()
            .to_string()
            .contains("allow_unsigned_extensions")
    );

    // a file changed after it was signed is refused, even with unsigned extensions allowed and its key trusted
    let mut bytes = std::fs::read(&signed).unwrap();
    bytes[100] ^= 1;
    let changed = dir.join("changed.pintaildb_extension");
    std::fs::write(&changed, bytes).unwrap();
    let mut lax = connect_trusting(&hex);
    lax.query("SET allow_unsigned_extensions = true").unwrap();
    let refused = load(&mut lax, &changed).unwrap_err().to_string();
    assert!(refused.contains("changed after it was signed"), "{refused}");

    // signed by another key, with unsigned extensions allowed: it loads, as an unsigned one would
    let other = signed_demo(&scratch("signed-other"), "other.pintaildb_extension", &new_key());
    let mut allowing = connect(true);
    load(&mut allowing, &other).unwrap();
    assert_eq!(text(&mut allowing, "SELECT demo_add(1, 2)"), "3");

    // what the setting takes
    let mut context = connect(false);
    let bad = error(&mut context, "SET trusted_extension_keys = ['abc']");
    assert!(bad.contains("not an ed25519 public key"), "{bad}");
    context
        .query(&format!("SET trusted_extension_keys = ['{hex}', '{hex}']"))
        .unwrap();
    assert_eq!(
        text(&mut context, "SELECT len(current_setting('trusted_extension_keys'))"),
        "1"
    );
    context.query("RESET trusted_extension_keys").unwrap();
    assert_eq!(
        text(
            &mut context,
            "SELECT current_setting('trusted_extension_keys')::VARCHAR"
        ),
        "[]"
    );
}

fn connect_trusting(hex: &str) -> ClientContext {
    let mut context = connect(false);
    context
        .query(&format!("SET trusted_extension_keys = ['{hex}']"))
        .unwrap();
    context
}
