//! A process that writes to a database file is killed at random moments, again and again, and after each time the file
//! has to hold what was committed: nothing that was confirmed is missing, no part of a transaction is there alone.
//!
//! What the process runs comes from a seed, step by step: transactions, single statements, changes of the schema,
//! checkpoints and rollbacks. The same steps run on a database in memory, which the file is compared with. Most steps
//! save their number in the same transaction, so that the file says how far it got.
//!
//! The kill leaves everything that was written with the system, so this doesn't show a missing sync; a power cut is the
//! subject of `interrupted_checkpoint` in `pintaildb-database`.
//!
//! For longer runs, with other seeds each time:
//! `PINTAILDB_CRASH_SECONDS=600 cargo test -p pintaildb --test random_crashes -- --ignored --nocapture`.
//! `PINTAILDB_CRASH_SEED` repeats one. The statements are the same then, the moments of the kills are not; a failure
//! names a copy of the files as the kill left them, with the statements of all steps in `statements.sql`.

use pintaildb::{Connection, Database};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `splitmix64`: the same numbers from the same seed, everywhere.
#[derive(Clone)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// From `from` up to, but not including, `to`.
    fn range(&mut self, from: i64, to: i64) -> i64 {
        from + (self.next() % (to - from) as u64) as i64
    }

    fn chance(&mut self, percent: i64) -> bool {
        self.range(0, 100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.range(0, items.len() as i64) as usize]
    }
}

const TYPES: [&str; 9] = [
    "INTEGER",
    "BIGINT",
    "VARCHAR",
    "DOUBLE",
    "DATE",
    "DECIMAL(12,2)",
    "BOOLEAN",
    "INTEGER[]",
    "STRUCT(a INTEGER, b VARCHAR)",
];

/// A value of type `ty` that depends on `of`, a column or a number, and differs with each call. Some are NULL.
fn value(random: &mut Random, ty: &str, of: &str) -> String {
    let n = format!("({of} * {} + {})", random.range(1, 50), random.range(0, 1000));
    let value = match ty {
        "INTEGER" => format!("{n} % 1000"),
        "BIGINT" => n.clone(),
        "VARCHAR" if random.chance(10) => {
            format!("CASE WHEN {n} % 97 = 0 THEN repeat('long ' || {n}, 300) ELSE 'short' END")
        }
        "VARCHAR" => format!("'text ' || {n} % {}", random.range(2, 5000)),
        "DOUBLE" => format!("{n} / 8.0"),
        "DATE" => format!("DATE '2000-01-01' + ({n} % 10000)::INTEGER"),
        "DECIMAL(12,2)" => format!("{n} % 100000"),
        "BOOLEAN" => format!("{n} % 3 = 0"),
        "INTEGER[]" => format!("[{n} % 100, NULL, 7]"),
        _ => format!("{{'a': {n} % 100, 'b': 'field ' || {n} % 9}}"),
    };
    let nulls = random.range(2, 30);
    format!("(CASE WHEN {n} % {nulls} = 1 THEN NULL ELSE {value} END)::{ty}")
}

#[derive(Clone)]
struct Table {
    name: String,
    /// the columns after `k BIGINT`, whose values are all different, whether it is a key or not
    columns: Vec<(String, &'static str)>,
    has_key: bool,
    /// all values of `k` are below this
    next: i64,
    index: Option<String>,
}

/// What a step runs.
struct Step {
    statements: Vec<String>,
    /// Whether its transaction saves the number of the step.
    saves_number: bool,
    /// Whether the database has another content after it.
    changes: bool,
}

/// The steps that follow from a seed, each after the other.
struct Steps {
    random: Random,
    tables: Vec<Table>,
    views: Vec<String>,
    /// for names that no entry had before
    names: usize,
    number: i64,
}

const MAX_TABLES: usize = 4;

impl Steps {
    fn new(seed: u64) -> Self {
        Self {
            random: Random(seed),
            tables: Vec::new(),
            views: Vec::new(),
            names: 0,
            number: 0,
        }
    }

    fn name(&mut self, kind: &str) -> String {
        self.names += 1;
        format!("{kind}{}", self.names)
    }

    fn next(&mut self) -> Step {
        self.number += 1;
        let number = format!("UPDATE progress SET step = {}", self.number);
        let in_transaction = |mut statements: Vec<String>| {
            statements.insert(0, "BEGIN".into());
            statements.extend([number.clone(), "COMMIT".into()]);
            Step {
                statements,
                saves_number: true,
                changes: true,
            }
        };
        let alone = |statement: String| Step {
            statements: vec![statement],
            saves_number: false,
            changes: true,
        };
        if self.tables.is_empty() {
            return in_transaction(vec![self.create_table()]);
        }
        match self.random.range(0, 100) {
            0..45 => {
                let count = self.random.range(1, 5);
                in_transaction((0..count).map(|_| self.change_rows()).collect())
            }
            45..65 => alone(self.change_rows()),
            65..80 => in_transaction(vec![self.change_schema()]),
            80..85 => alone(self.change_schema()),
            85..93 => Step {
                statements: vec!["CHECKPOINT".into()],
                saves_number: false,
                changes: false,
            },
            _ => {
                let tables = self.tables.clone();
                let mut statements = vec!["BEGIN".to_string()];
                for _ in 0..self.random.range(1, 4) {
                    statements.push(self.change_rows());
                }
                statements.push("ROLLBACK".into());
                self.tables = tables;
                Step {
                    statements,
                    saves_number: false,
                    changes: false,
                }
            }
        }
    }

    fn create_table(&mut self) -> String {
        let name = self.name("t");
        let columns: Vec<_> = (0..self.random.range(1, 5))
            .map(|_| (self.name("c"), *self.random.pick(&TYPES)))
            .collect();
        let has_key = self.random.chance(50);
        let key = if has_key { " PRIMARY KEY" } else { "" };
        let definitions: String = columns.iter().map(|(name, ty)| format!(", {name} {ty}")).collect();
        let sql = format!("CREATE TABLE {name} (k BIGINT{key}{definitions})");
        self.tables.push(Table {
            name,
            columns,
            has_key,
            next: 0,
            index: None,
        });
        sql
    }

    /// A condition on `k`, qualified with `table`, which some or many of its rows meet.
    fn some_rows(random: &mut Random, table: &str, next: i64) -> String {
        let next = next.max(1);
        match random.range(0, 4) {
            0 => format!("{table}.k = {}", random.range(0, next)),
            1 => {
                let parts = random.range(2, 50);
                format!("{table}.k % {parts} = {}", random.range(0, parts))
            }
            _ => {
                let from = random.range(0, next);
                let to = from + random.range(1, (next / 2).max(2));
                format!("{table}.k BETWEEN {from} AND {to}")
            }
        }
    }

    /// An INSERT, UPDATE, DELETE, upsert or MERGE of one of the tables.
    fn change_rows(&mut self) -> String {
        let random = &mut self.random;
        let position = random.range(0, self.tables.len() as i64) as usize;
        let table = &mut self.tables[position];
        let name = table.name.clone();
        let rows = match random.range(0, 10) {
            0..6 => random.range(1, 60),
            6..9 => random.range(500, 5000),
            _ => random.range(5000, 20000),
        };
        let values = |random: &mut Random, columns: &[(String, &'static str)]| -> String {
            columns
                .iter()
                .map(|(_, ty)| format!(", {}", value(random, ty, "i")))
                .collect()
        };
        let kind = if table.next == 0 { 0 } else { random.range(0, 100) };
        match kind {
            0..40 => {
                let values = values(random, &table.columns);
                let from = table.next;
                table.next += rows;
                format!(
                    "INSERT INTO {name} SELECT i{values} FROM range({from}, {}) r(i)",
                    table.next
                )
            }
            40..60 => {
                let (column, ty) = random.pick(&table.columns).clone();
                let value = value(random, ty, "k");
                let some = Self::some_rows(random, &name, table.next);
                format!("UPDATE {name} SET {column} = {value} WHERE {some}")
            }
            60..75 => {
                let some = Self::some_rows(random, &name, table.next);
                format!("DELETE FROM {name} WHERE {some}")
            }
            75..77 => format!("DELETE FROM {name}"),
            77..78 => format!("TRUNCATE {name}"),
            _ => {
                // some of these rows are there, others are new
                let from = random.range(0, table.next);
                let to = from + rows;
                table.next = table.next.max(to);
                if table.has_key && random.chance(50) {
                    let values = values(random, &table.columns);
                    let (column, _) = random.pick(&table.columns);
                    let action = match random.range(0, 3) {
                        0 => "DO NOTHING".to_string(),
                        1 => format!("(k) DO UPDATE SET {column} = excluded.{column}"),
                        _ => format!("(k) DO UPDATE SET {column} = excluded.{column} WHERE {name}.k % 3 = 0"),
                    };
                    return format!(
                        "INSERT INTO {name} SELECT i{values} FROM range({from}, {to}) r(i) ON CONFLICT {action}"
                    );
                }
                let (column, ty) = random.pick(&table.columns).clone();
                let value = value(random, ty, "i");
                let delete = if random.chance(50) {
                    "WHEN MATCHED AND t.k % 5 = 0 THEN DELETE "
                } else {
                    ""
                };
                format!(
                    "MERGE INTO {name} t USING (SELECT i AS k, {value} AS v FROM range({from}, {to}) r(i)) s ON t.k = s.k \
                     {delete}WHEN MATCHED THEN UPDATE SET {column} = s.v \
                     WHEN NOT MATCHED THEN INSERT (k, {column}) VALUES (s.k, s.v)"
                )
            }
        }
    }

    /// One change of the schema.
    fn change_schema(&mut self) -> String {
        if self.tables.len() < 2 {
            return self.create_table();
        }
        let position = self.random.range(0, self.tables.len() as i64) as usize;
        let full = self.tables.len() >= MAX_TABLES;
        let kind = self.random.range(0, 12);
        match kind {
            0 | 1 if !full => return self.create_table(),
            2 if !full => {
                let name = self.name("t");
                let mut copy = self.tables[position].clone();
                let sql = format!("CREATE TABLE {name} AS FROM {}", copy.name);
                copy.name = name;
                copy.has_key = false;
                copy.index = None;
                self.tables.push(copy);
                return sql;
            }
            0..3 => return format!("DROP TABLE {}", self.tables.remove(position).name),
            3 => {
                if self.views.len() > 2 {
                    return format!("DROP VIEW {}", self.views.remove(0));
                }
                let name = self.name("v");
                self.views.push(name.clone());
                return format!("CREATE VIEW {name} AS SELECT step + {} AS s FROM progress", self.number);
            }
            _ => {}
        }
        // an index has to go before anything else of its table can change
        if let Some(index) = self.tables[position].index.take() {
            return format!("DROP INDEX {index}");
        }
        let new_name = self.name("n");
        let random = &mut self.random;
        let table = &mut self.tables[position];
        let name = table.name.clone();
        let column = random.range(0, table.columns.len() as i64) as usize;
        let (column_name, ty) = table.columns[column].clone();
        match kind {
            _ if table.columns.len() > 6 || kind == 6 && table.columns.len() > 1 => {
                table.columns.remove(column);
                format!("ALTER TABLE {name} DROP COLUMN {column_name}")
            }
            4 | 5 if matches!(ty, "INTEGER" | "BIGINT" | "VARCHAR" | "DATE") => {
                table.index = Some(new_name.clone());
                format!("CREATE INDEX {new_name} ON {name} ({column_name})")
            }
            7 if ty == "INTEGER" => {
                table.columns[column].1 = "BIGINT";
                format!("ALTER TABLE {name} ALTER {column_name} TYPE BIGINT")
            }
            8 => {
                table.columns[column].0 = new_name.clone();
                format!("ALTER TABLE {name} RENAME {column_name} TO {new_name}")
            }
            9 => {
                table.name = new_name.clone();
                format!("ALTER TABLE {name} RENAME TO {new_name}")
            }
            _ => {
                let ty = *random.pick(&TYPES);
                let of = random.range(0, 1000).to_string();
                let default = value(random, ty, &of);
                table.columns.push((new_name.clone(), ty));
                format!("ALTER TABLE {name} ADD COLUMN {new_name} {ty} DEFAULT {default}")
            }
        }
    }
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn run(connection: &mut Connection, step: &Step) {
    for statement in &step.statements {
        rows(connection, statement);
    }
}

/// `file`, or a database in memory, as `f`, which is the one in use. The seed says what its row groups and blocks are
/// like, and when a commit starts a checkpoint.
fn open(file: Option<&Path>, seed: u64) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let path = file.map_or(":memory:".into(), |file| file.display().to_string());
    let options = match (file, seed % 3) {
        (None, _) | (_, 0) => "",
        (_, 1) => " (ROW_GROUP_SIZE 2048)",
        _ => " (ROW_GROUP_SIZE 4096, BLOCK_SIZE 16384)",
    };
    let threshold = ["16MB", "1MB", "20KB", "1TB"][(seed / 3 % 4) as usize];
    rows(&mut connection, &format!("SET checkpoint_threshold = '{threshold}'"));
    rows(&mut connection, &format!("ATTACH '{path}' AS f{options}"));
    rows(&mut connection, "USE f");
    connection
}

fn create(connection: &mut Connection) {
    rows(connection, "CREATE TABLE progress (step BIGINT)");
    rows(connection, "INSERT INTO progress VALUES (0)");
}

/// Everything in the database that two with the same content have in common.
fn contents(connection: &mut Connection, random: &mut Random) -> Vec<String> {
    let mut contents = rows(
        connection,
        "SELECT 'view', view_name FROM pintaildb_views() WHERE NOT internal AND database_name = 'f' ORDER BY ALL",
    );
    contents.extend(rows(
        connection,
        "SELECT 'index', table_name, index_name FROM pintaildb_indexes() WHERE database_name = 'f' ORDER BY ALL",
    ));
    contents.extend(rows(
        connection,
        "SELECT 'column', table_name, column_name, data_type, is_nullable FROM pintaildb_columns() \
         WHERE NOT internal AND database_name = 'f' ORDER BY table_name, column_index",
    ));
    let tables = rows(
        connection,
        "SELECT table_name, string_agg(column_name, ', ' ORDER BY column_index) FROM pintaildb_columns() \
         WHERE database_name = 'f' AND table_name IN (SELECT table_name FROM pintaildb_tables() \
         WHERE database_name = 'f' AND table_name <> 'progress') GROUP BY ALL ORDER BY ALL",
    );
    for table in tables {
        let (name, columns) = table.split_once('|').expect("two columns");
        let all = format!("count(*), sum(hash({columns})::HUGEINT)");
        contents.extend(rows(connection, &format!("SELECT '{name}', {all} FROM {name}")));
        // what skips row groups or goes by the index of a key has to find the same
        for _ in 0..3 {
            let some = Steps::some_rows(random, name, 20000);
            contents.extend(rows(
                connection,
                &format!("SELECT '{some}', {all} FROM {name} WHERE {some}"),
            ));
        }
    }
    contents
}

fn directory_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("random_crashes_{name}"))
}

/// A new, empty directory.
fn directory(name: &str) -> PathBuf {
    let directory = directory_path(name);
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

const WRITER: &str = "PINTAILDB_CRASH_WRITER";

/// The process that is killed: another run of this program, with only this test and the variable. It goes on from a
/// step for ever, and says which steps it has done.
#[test]
fn writer() {
    let Ok(what) = std::env::var(WRITER) else {
        return;
    };
    let (seed, from, file) = {
        let mut parts = what.splitn(3, ' ');
        let mut part = || parts.next().expect("three parts");
        (
            part().parse().unwrap(),
            part().parse::<i64>().unwrap(),
            part().to_string(),
        )
    };
    let mut connection = open(Some(Path::new(&file)), seed);
    let mut steps = Steps::new(seed);
    loop {
        let step = steps.next();
        if steps.number >= from {
            run(&mut connection, &step);
            println!("done {}", steps.number);
        }
    }
}

/// Starts the writer at step `from` and kills it some time after it has done `after` steps. Returns the last it has done.
fn write_and_kill(seed: u64, from: i64, file: &Path, after: i64, pause: Duration) -> i64 {
    let mut writer = Command::new(std::env::current_exe().unwrap())
        .args(["writer", "--exact", "--nocapture", "--test-threads=1"])
        .env(WRITER, format!("{seed} {from} {}", file.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut errors = writer.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = errors.read_to_string(&mut text);
        text
    });
    let mut done = from - 1;
    let mut killed = false;
    let mut lines = BufReader::new(writer.stdout.take().unwrap()).lines();
    loop {
        if !killed && done >= from - 1 + after {
            std::thread::sleep(pause);
            // (whether it still runs shows below)
            let _ = writer.kill();
            killed = true;
        }
        // (the test's name can be in front of the first)
        match lines.next() {
            Some(Ok(line)) => {
                if let Some(number) = line.rsplit_once("done ").and_then(|(_, number)| number.parse().ok()) {
                    done = number;
                }
            }
            _ => break,
        }
    }
    let status = writer.wait().unwrap();
    let errors = errors.join().unwrap();
    // it never ends by itself but with a panic
    assert!(
        killed && !errors.contains("panicked"),
        "seed {seed}, step {}: {status}\n{errors}",
        done + 1
    );
    done
}

/// What the file has to hold: a database in memory that has done the same steps.
struct Model {
    connection: Connection,
    steps: Steps,
    upcoming: Step,
    /// how many steps it has done
    done: i64,
}

impl Model {
    fn new(seed: u64) -> Self {
        let mut connection = open(None, seed);
        create(&mut connection);
        let mut steps = Steps::new(seed);
        let upcoming = steps.next();
        Self {
            connection,
            steps,
            upcoming,
            done: 0,
        }
    }

    /// Does the next step. Returns whether that saves its number.
    fn go_on(&mut self) -> bool {
        if self.upcoming.changes {
            run(&mut self.connection, &self.upcoming);
        }
        self.done += 1;
        std::mem::replace(&mut self.upcoming, self.steps.next()).saves_number
    }
}

fn copy_files(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// Writes what the first `count` steps of `seed` run to `file`, one step after the other.
fn write_statements(seed: u64, count: i64, file: &Path) {
    let mut steps = Steps::new(seed);
    let mut text = String::new();
    while steps.number < count {
        let statements = steps.next().statements.join(";\n");
        text += &format!("-- step {}\n{statements};\n", steps.number);
    }
    std::fs::write(file, text).unwrap();
}

/// Kills the writer of one file `kills` times, or until `deadline`. Returns how many kills and steps there were.
fn crashes(seed: u64, kills: usize, deadline: Option<Instant>) -> (usize, i64) {
    let files = directory(&format!("{seed}"));
    let file = files.join("f.db");
    create(&mut open(Some(&file), seed));
    let mut model = Model::new(seed);
    // the last step that the file said it had
    let mut saved = 0;
    // other numbers than those of the steps
    let mut random = Random(!seed);
    let mut round = 0;
    while round < kills && deadline.is_none_or(|deadline| Instant::now() < deadline) {
        round += 1;
        let after = random.range(0, 12);
        // most while it does the next step or two, some in the middle of a larger one
        let longest = if random.chance(25) { 400_000 } else { 30_000 };
        let pause = Duration::from_micros(random.range(0, longest) as u64);
        let confirmed = write_and_kill(seed, model.done + 1, &file, after, pause);

        // looked at in a copy, so that the next writer finds the files as the kill left them
        let (copy, kept) = (directory(&format!("{seed}_copy")), directory(&format!("{seed}_killed")));
        copy_files(&files, &copy);
        copy_files(&files, &kept);
        // (with the two steps that the writer can have been at)
        write_statements(seed, confirmed + 2, &kept.join("statements.sql"));
        let whence = format!(
            "seed {seed}, kill {round}, step {confirmed} confirmed, files as the kill left them: {}",
            kept.display()
        );
        println!("{whence}");
        let path = copy.join("f.db");
        let mut found = open(Some(&path), seed);
        let number: i64 = rows(&mut found, "SELECT step FROM progress")[0].parse().unwrap();
        assert!(
            number >= saved,
            "{whence}: the file had step {saved}, and has {number} now"
        );
        saved = number;
        while model.done < number.max(confirmed) {
            let saves_number = model.go_on();
            assert!(
                !saves_number || model.done <= number,
                "{whence}: step {} is lost, the last one in the file is {number}",
                model.done
            );
        }

        let lookups = random.clone();
        random.next();
        let contents_of = |connection: &mut Connection| contents(connection, &mut lookups.clone());
        let in_file = contents_of(&mut found);
        let mut expected = contents_of(&mut model.connection);
        if in_file != expected && !model.upcoming.saves_number {
            // a statement alone saves no number: it can be committed without being confirmed
            model.go_on();
            expected = contents_of(&mut model.connection);
        }
        assert_eq!(
            in_file, expected,
            "{whence}: after step {} (left: the file)",
            model.done
        );
        // and once more from what closing it wrote
        drop(found);
        let mut found = open(Some(&path), seed);
        assert_eq!(contents_of(&mut found), expected, "{whence}: closed and opened again");
    }
    // a failure doesn't come here: its files stay
    for name in [format!("{seed}"), format!("{seed}_copy"), format!("{seed}_killed")] {
        std::fs::remove_dir_all(directory_path(&name)).unwrap();
    }
    (round, model.done)
}

// one for each size of row groups and blocks, each with another checkpoint_threshold
#[test]
fn a_killed_process_loses_nothing_it_confirmed() {
    crashes(3, 12, None);
}

#[test]
fn a_killed_process_loses_nothing_with_small_row_groups() {
    crashes(7, 12, None);
}

#[test]
fn a_killed_process_loses_nothing_with_small_blocks() {
    crashes(11, 12, None);
}

/// As many files as there is time for, each with another seed.
#[test]
#[ignore = "runs for minutes: see the top of the file"]
fn for_minutes() {
    let number = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|text| text.parse::<u64>().expect("a number"))
    };
    let seconds = number("PINTAILDB_CRASH_SECONDS").unwrap_or(120);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let now = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let mut seed = number("PINTAILDB_CRASH_SEED").unwrap_or_else(now);
    let (mut files, mut kills, mut steps) = (0, 0, 0);
    while Instant::now() < deadline {
        let (killed, done) = crashes(seed, 40, Some(deadline));
        files += 1;
        kills += killed;
        steps += done;
        seed += 1;
    }
    println!("{files} files, {kills} kills, {steps} steps");
}
