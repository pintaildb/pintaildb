//! `.save` and `.run`: statements kept under a name. Each is a file `NAME.sql` in `~/.pintaildb_queries`, so a user can also
//! read and change them elsewhere.

use crate::{CommandResult, Shell, secrets};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// The longest name; a file system takes 255 bytes.
const LONGEST_NAME: usize = 60;
/// How much of a statement the list shows.
const SHOWN: usize = 60;

/// Where the statements are kept.
pub fn folder() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(folder) = set("PINTAILDB_QUERIES") {
        return Some(folder.into());
    }
    let home = set("HOME").or_else(|| set("USERPROFILE"))?;
    Some(Path::new(&home).join(".pintaildb_queries"))
}

/// The file of the statement `name`. Capitals don't count, as some file systems don't tell them apart either.
fn file(folder: &Path, name: &str) -> Result<PathBuf, String> {
    let fits = !name.is_empty() && name.chars().count() <= LONGEST_NAME;
    if !fits || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
        return Err(format!(
            "\"{name}\" can't be a name: use up to {LONGEST_NAME} letters, digits, _ and -"
        ));
    }
    Ok(folder.join(format!("{}.sql", name.to_lowercase())))
}

fn read(folder: &Path, name: &str) -> Result<String, String> {
    fs::read_to_string(file(folder, name)?).map_err(|error| match error.kind() {
        ErrorKind::NotFound => format!("There is no saved query \"{name}\"; .run lists them"),
        _ => format!("Could not read the saved query \"{name}\": {error}"),
    })
}

fn write(folder: &Path, name: &str, statement: &str, replace: bool) -> Result<(), String> {
    let path = file(folder, name)?;
    if secrets::carries_secret(statement) {
        return Err("The statement carries a password or a key, so it is not saved".into());
    }
    if !replace && path.exists() {
        return Err(format!(
            "There is a saved query \"{name}\" already; .save --replace {name} overwrites it"
        ));
    }
    // all of it or nothing: a full disk leaves the old one as it was
    let new = folder.join(format!(".new-{}", std::process::id()));
    let written = create_folder(folder)
        .and_then(|()| create_file(&new))
        .and_then(|mut file| file.write_all(format!("{}\n", statement.trim()).as_bytes()))
        .and_then(|()| fs::rename(&new, &path));
    written.map_err(|error| {
        let _ = fs::remove_file(&new);
        format!("Could not save the query in \"{}\": {error}", folder.display())
    })
}

fn delete(folder: &Path, name: &str) -> Result<(), String> {
    fs::remove_file(file(folder, name)?).map_err(|error| match error.kind() {
        ErrorKind::NotFound => format!("There is no saved query \"{name}\"; .run lists them"),
        _ => format!("Could not delete the saved query \"{name}\": {error}"),
    })
}

/// Only the user may read them, as with the history.
fn create_folder(folder: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

fn create_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// The names of the saved statements, in order.
pub fn names(folder: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let name = name.strip_suffix(".sql")?;
            // another one could not be run
            (file(folder, name).is_ok() && name.to_lowercase() == name).then(|| name.to_string())
        })
        .collect();
    names.sort_unstable();
    names
}

/// The list: each name with the start of its statement.
fn list(folder: &Path) -> String {
    let names = names(folder);
    if names.is_empty() {
        return "There are no saved queries. .save NAME keeps the last statement.\n".into();
    }
    let widest = names.iter().map(|name| name.chars().count()).max().unwrap_or(0);
    names
        .iter()
        .map(|name| {
            let statement = read(folder, name).unwrap_or_default();
            format!("{name:widest$}  {}\n", start(&statement))
        })
        .collect()
}

/// The start of `statement` on one line.
fn start(statement: &str) -> String {
    let words: Vec<&str> = statement.split_whitespace().collect();
    let line = words.join(" ");
    // (a file changed elsewhere could have signs that act on the terminal)
    let mut shown: String = line.chars().filter(|c| !c.is_control()).take(SHOWN).collect();
    if line.chars().count() > SHOWN {
        shown.push('…');
    }
    shown
}

/// The folder, or what stands against using it.
fn usable_folder(shell: &Shell, command: &str) -> Result<PathBuf, String> {
    if shell.safe_mode {
        return Err(format!("{command} cannot be used in -safe mode"));
    }
    folder().ok_or_else(|| "There is no home folder; PINTAILDB_QUERIES can name one for the queries".into())
}

fn answer(shell: &mut Shell, outcome: Result<String, String>) -> CommandResult {
    match outcome {
        Ok(text) => {
            shell.print(&text);
            CommandResult::Success
        }
        Err(message) => {
            shell.eprint(&format!("{message}\n"));
            CommandResult::Fail
        }
    }
}

/// `.save NAME`, `.save --replace NAME`, `.save --delete NAME`.
pub fn save(shell: &mut Shell, args: &[String]) -> CommandResult {
    let (option, name) = match args {
        [_, name] if !name.starts_with("--") => ("", name),
        [_, option, name] => (option.as_str(), name),
        _ => return CommandResult::PrintUsage,
    };
    if !["", "--replace", "--delete"].contains(&option) {
        return CommandResult::PrintUsage;
    }
    let outcome = usable_folder(shell, ".save").and_then(|folder| {
        if option == "--delete" {
            return delete(&folder, name).map(|()| format!("Deleted {name}\n"));
        }
        let history = shell.history.as_deref().ok_or(".save works only at the prompt")?;
        let last = history.iter().rev().find(|entry| !entry.starts_with('.'));
        let statement = last.ok_or("There is no statement to save yet")?;
        write(&folder, name, statement, option == "--replace")?;
        Ok(format!("Saved {name}: {}\n", start(statement)))
    });
    answer(shell, outcome)
}

/// `.run NAME`; `.run` alone lists the names.
pub fn run(shell: &mut Shell, args: &[String]) -> CommandResult {
    let folder = match usable_folder(shell, ".run") {
        Ok(folder) => folder,
        Err(message) => return answer(shell, Err(message)),
    };
    let statement = match args {
        [_] => return answer(shell, Ok(list(&folder))),
        [_, name] => read(&folder, name),
        _ => return CommandResult::PrintUsage,
    };
    let statement = match statement {
        Ok(statement) => statement,
        Err(message) => return answer(shell, Err(message)),
    };
    // as if it had been typed: with the rows and the time after it, but only at the prompt
    shell.typed = shell.history.is_some();
    let errors = shell.run_one_sql_line(&statement);
    shell.typed = false;
    if errors > 0 {
        CommandResult::Fail
    } else {
        CommandResult::Success
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own that goes away with the test.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("pintaildb-saved-{name}-{}", std::process::id())))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_statement_is_saved_replaced_and_deleted() {
        let folder = Folder::new("all");
        let folder = folder.0.as_path();
        assert!(names(folder).is_empty());
        write(folder, "Sales", "SELECT 1;", false).unwrap();
        write(folder, "b-2", "SELECT 'é',\n  2;", false).unwrap();
        assert_eq!(names(folder), ["b-2", "sales"]);
        assert_eq!(read(folder, "SALES").unwrap(), "SELECT 1;\n");
        assert_eq!(list(folder), "b-2    SELECT 'é', 2;\nsales  SELECT 1;\n");
        assert!(
            write(folder, "sales", "SELECT 3;", false)
                .unwrap_err()
                .contains("already")
        );
        assert_eq!(read(folder, "sales").unwrap(), "SELECT 1;\n");
        write(folder, "sales", "SELECT 3;", true).unwrap();
        assert_eq!(read(folder, "sales").unwrap(), "SELECT 3;\n");
        delete(folder, "sales").unwrap();
        assert!(delete(folder, "sales").unwrap_err().contains("no saved query"));
        assert!(read(folder, "sales").unwrap_err().contains("no saved query"));
        // nothing else is left in the folder
        assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
    }

    #[test]
    fn a_name_stays_in_the_folder() {
        let folder = Path::new("queries");
        for name in ["", "..", "../x", "a/b", "a\\b", "a b", "a.sql", "-- x", &"x".repeat(61)] {
            assert!(file(folder, name).is_err(), "{name:?}");
        }
        assert_eq!(file(folder, "Été_1-b").unwrap(), folder.join("été_1-b.sql"));
    }

    #[test]
    fn a_statement_with_a_password_is_not_saved() {
        let folder = Folder::new("secret");
        let error = write(&folder.0, "s", "CREATE SECRET (TYPE s3, SECRET 'x');", false).unwrap_err();
        assert!(error.contains("password"), "{error}");
        assert!(!folder.0.exists());
    }

    #[test]
    fn a_long_statement_is_cut_in_the_list() {
        assert_eq!(start("SELECT\n\t1;"), "SELECT 1;");
        let shown = start(&"é".repeat(100));
        assert_eq!(shown.chars().count(), SHOWN + 1);
        assert!(shown.ends_with('…'));
        assert_eq!(start("SELECT '\u{1b}[2J';"), "SELECT '[2J';");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("mode");
        write(&folder.0, "a", "SELECT 1;", false).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o077;
        assert_eq!((mode(&folder.0), mode(&folder.0.join("a.sql"))), (0, 0));
    }
}
