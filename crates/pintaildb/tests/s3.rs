//! `s3://` files read with SQL (docs/OBJECT_STORAGE_DESIGN.md, 4d), from the S3 of the test's own server
//! (`pintaildb_httpfs::test_server`), which checks every request's signature: credentials from a secret and from the
//! `s3_*` settings, a secret's scope, globs by listing (a page at a time), a region S3 corrects, and C++'s errors.

use pintaildb::{Database, Value};
use pintaildb_httpfs::test_server::{S3Credentials, TestServer};
use std::sync::atomic::Ordering;

fn text(connection: &mut pintaildb::Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn error(connection: &mut pintaildb::Connection, sql: &str) -> String {
    connection
        .query(sql)
        .err()
        .unwrap_or_else(|| panic!("{sql} ran"))
        .to_string()
}

#[test]
fn reads_s3_files_with_signed_requests() {
    let dir = std::env::temp_dir().join(format!("pintail-s3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.to_str().unwrap().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(200000)) TO '{local}/t.parquet' \
             (ROW_GROUP_SIZE 10000); \
             COPY (SELECT range AS i FROM range(1000)) TO '{local}/a.csv'; \
             COPY (SELECT range AS i FROM range(10)) TO '{local}/b.csv'"
        ))
        .unwrap();
    let server = TestServer::start();
    for (key, file) in [
        ("bucket/dir/t.parquet", "t.parquet"),
        ("bucket/dir/a.csv", "a.csv"),
        ("bucket/dir/sub/b.csv", "b.csv"),
        ("bucket/other/a b.csv", "a.csv"),
    ] {
        server.put(key, std::fs::read(format!("{local}/{file}")).unwrap());
    }
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let port = server.port;
    let secret = |name: &str, secret: &str, region: &str, scope: &str| {
        format!(
            "CREATE OR REPLACE SECRET {name} (TYPE s3, KEY_ID 'key', SECRET '{secret}', REGION '{region}', \
             ENDPOINT '127.0.0.1:{port}', USE_SSL false, URL_STYLE 'path'{scope})"
        )
    };
    connection.query(&secret("s", "secret", "eu-west-1", "")).unwrap();

    // Parquet with range requests, and the secret's keys redacted
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/dir/t.parquet'"),
        "19999900000"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT secret_string FROM pintaildb_secrets() WHERE name = 's'"
        ),
        format!(
            "name=s;type=s3;provider=config;serializable=true;scope=s3://,s3n://,s3a://;endpoint=127.0.0.1:{port};\
             key_id=key;region=eu-west-1;secret=redacted;url_style=path;use_ssl=false"
        )
    );
    assert_eq!(
        text(&mut connection, "SELECT name FROM which_secret('s3://bucket/x', 's3')"),
        "s"
    );

    // globs list the bucket, a page at a time, and match a segment at a time
    server.behaviour.list_page_size.store(1, Ordering::SeqCst);
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM read_csv('s3://bucket/dir/*.csv')"),
        "499500"
    );
    assert!(server.behaviour.lists.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        text(
            &mut connection,
            "SELECT sum(i) FROM read_csv('s3://bucket/dir/**/*.csv')"
        ),
        "499545"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM read_csv('s3://bucket/other/a b.csv')"
        ),
        "1000"
    );
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM glob('s3://bucket/**')"),
        "4"
    );

    // a missing object is HEAD's 404
    assert_eq!(
        error(&mut connection, "SELECT * FROM 's3://bucket/none.parquet'"),
        "HTTP Error: HTTP HEAD error checking 's3://bucket/none.parquet' (HTTP 404 Not Found)"
    );

    // a secret signed for another region: S3 names the bucket's, and the request is sent again there
    connection.query(&secret("s", "secret", "us-east-1", "")).unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/dir/a.csv'"),
        "1000"
    );

    // wrong keys: HEAD's 403, then the ranged GET's, with what S3 said
    connection.query(&secret("s", "wrong", "eu-west-1", "")).unwrap();
    assert_eq!(
        error(&mut connection, "SELECT count(*) FROM 's3://bucket/dir/a.csv'"),
        "HTTP Error: HTTP GET error reading 's3://bucket/dir/a.csv' (HTTP 403 Forbidden)\n\nSignatureDoesNotMatch: \
         SignatureDoesNotMatch & more\n\nAuthentication Failure - this is usually caused by invalid or missing \
         credentials.\n* Credentials are provided, but they did not work."
    );

    // a secret whose scope is another bucket's is not used: the settings are
    connection
        .query(&secret("s", "secret", "eu-west-1", ", SCOPE 's3://elsewhere'"))
        .unwrap();
    // (the endpoint comes first, or the request would go to Amazon's)
    connection
        .query(&format!(
            "SET s3_endpoint = 'http://127.0.0.1:{port}'; SET s3_url_style = 'path'"
        ))
        .unwrap();
    let refused = error(&mut connection, "SELECT count(*) FROM 's3://bucket/dir/a.csv'");
    assert!(
        refused.contains(
            "Authentication Failure - this is usually caused by invalid or missing credentials.\n* No \
             credentials are provided."
        ),
        "{refused}"
    );
    connection
        .query("SET s3_access_key_id = 'key'; SET s3_secret_access_key = 'secret'; SET s3_region = 'eu-west-1'")
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/dir/a.csv'"),
        "1000"
    );
    assert!(
        error(&mut connection, "SET s3_url_style = 'sideways'")
            .contains("Invalid S3 URL style 'sideways': expected 'vhost', 'virtual', 'path', or an empty string")
    );
    assert!(
        error(&mut connection, "CREATE SECRET bad (TYPE s3, URL_STYLE 'sideways')").contains("Invalid S3 URL style")
    );
    // an R2 secret's account names its endpoint, path-style
    connection
        .query("CREATE SECRET r (TYPE r2, ACCOUNT_ID 'acct', KEY_ID 'k', SECRET 'x')")
        .unwrap();
    let r2 = text(
        &mut connection,
        "SELECT secret_string FROM pintaildb_secrets() WHERE name = 'r'",
    );
    assert!(
        r2.contains("endpoint=acct.r2.cloudflarestorage.com") && r2.contains("url_style=path"),
        "{r2}"
    );
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `COPY ... TO 's3://...'`: an object in one PUT, a large one by multipart upload, partitioned writes and OVERWRITE,
/// and failures that leave no upload behind (docs/OBJECT_STORAGE_DESIGN.md, 4e).
#[test]
fn writes_s3_files_by_upload() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    let b = &server.behaviour;
    let pending = || b.uploads.lock().unwrap().len();
    let stored = |key: &str| server.files.lock().unwrap().contains_key(&format!("/bucket/{key}"));

    // a small file is one PUT
    connection
        .query("COPY (SELECT range AS i FROM range(1000)) TO 's3://bucket/out/small.csv'")
        .unwrap();
    assert_eq!(b.object_puts.load(Ordering::SeqCst), 1);
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/out/small.csv'"),
        "499500"
    );
    connection
        .query("COPY (SELECT range AS i, range::VARCHAR AS s FROM range(100000)) TO 's3://bucket/out/t.parquet'")
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/out/t.parquet'"),
        "4999950000"
    );

    // past 5 MiB, a multipart upload: parts of 5 MiB (S3's minimum), then the rest, completed
    connection
        .query("COPY (SELECT range AS i, 'row number ' || range AS s FROM range(400000)) TO 's3://bucket/out/big.csv'")
        .unwrap();
    assert_eq!(b.completed_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(pending(), 0);
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/out/big.csv'"),
        "79999800000"
    );

    // partitioned: a file a directory, which must be empty without OVERWRITE
    let partitioned = "COPY (SELECT range % 3 AS k, range AS v FROM range(30)) TO 's3://bucket/parts' \
                       (FORMAT parquet, PARTITION_BY (k)";
    connection.query(&format!("{partitioned})")).unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM glob('s3://bucket/parts/**')"),
        "3"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT sum(v) FROM read_parquet('s3://bucket/parts/*/*.parquet', hive_partitioning = true) WHERE k = 1"
        ),
        "145"
    );
    assert!(
        error(&mut connection, &format!("{partitioned})"))
            .contains("Directory \"s3://bucket/parts\" is not empty! Enable OVERWRITE option to overwrite files")
    );
    server.put("bucket/parts/stray.txt", b"x".to_vec());
    connection.query(&format!("{partitioned}, OVERWRITE)")).unwrap();
    assert!(!stored("parts/stray.txt"));
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM glob('s3://bucket/parts/**')"),
        "3"
    );
    // OVERWRITE removes the files in one bulk delete (`POST ?delete`), not a DELETE each
    assert_eq!(*b.bulk_deletes.lock().unwrap(), [4]);
    assert_eq!(b.deletes.load(Ordering::SeqCst), 0);
    // a key S3 would not remove: C++'s error, naming it
    server.put("bucket/parts/stray.txt", b"x".to_vec());
    *b.refuse_delete.lock().unwrap() = Some("/bucket/parts/stray.txt".into());
    let failed = error(&mut connection, &format!("{partitioned}, OVERWRITE)"));
    assert!(
        failed.contains("S3 bulk delete for \"s3://bucket/parts/")
            && failed.ends_with("failed: \"parts/stray.txt\": AccessDenied: Access Denied"),
        "{failed}"
    );
    *b.refuse_delete.lock().unwrap() = None;
    // more keys than a request takes: requests of 1000
    for index in 0..1500 {
        server.put(&format!("bucket/many/f{index}.txt"), b"x".to_vec());
    }
    b.bulk_deletes.lock().unwrap().clear();
    connection
        .query(
            "COPY (SELECT range % 3 AS k, range AS v FROM range(30)) TO 's3://bucket/many' \
             (FORMAT parquet, PARTITION_BY (k), OVERWRITE)",
        )
        .unwrap();
    assert_eq!(*b.bulk_deletes.lock().unwrap(), [1000, 500]);
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM glob('s3://bucket/many/**')"),
        "3"
    );

    // a part S3 refuses: C++'s error, and the upload aborted
    b.refuse_part.store(2, Ordering::SeqCst);
    let failed = error(
        &mut connection,
        "COPY (SELECT range AS i, 'row number ' || range AS s FROM range(1000000)) TO 's3://bucket/out/fail.csv'",
    );
    assert!(
        failed.starts_with(
            "HTTP Error: HTTP PUT error uploading to 's3://bucket/out/fail.csv' (HTTP 403 Forbidden)\n\nAccessDenied"
        ),
        "{failed}"
    );
    b.refuse_part.store(0, Ordering::SeqCst);
    assert_eq!(b.aborted_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(pending(), 0);
    assert!(!stored("out/fail.csv"));

    // a query that fails after parts went up: the file is dropped unfinished, and its upload aborted
    let failed = error(
        &mut connection,
        "COPY (SELECT CASE WHEN range < 900000 THEN 'row number ' || range ELSE error('boom') END AS s \
         FROM range(1000000)) TO 's3://bucket/out/boom.csv'",
    );
    assert!(failed.contains("boom"), "{failed}");
    assert_eq!(pending(), 0);
    assert!(!stored("out/boom.csv"));

    // the uploader's limits
    connection.query("SET s3_uploader_max_filesize = '1MB'").unwrap();
    let failed = error(
        &mut connection,
        "COPY (SELECT range AS i FROM range(1000000)) TO 's3://bucket/out/limited.csv'",
    );
    assert!(
        failed.contains("S3 upload exceeds the configured maximum file size of 1000000 bytes"),
        "{failed}"
    );
    assert!(!stored("out/limited.csv"));
    connection.query("SET s3_uploader_max_parts_per_file = 0").unwrap();
    assert!(
        error(&mut connection, "COPY (SELECT 1) TO 's3://bucket/out/x.csv'")
            .contains("s3_uploader_max_parts_per_file must be between 1 and 10000")
    );
}

/// One S3 file written by several threads at once, each at the offset it was given (`S3UploadSession`): their
/// parts go up at the same time, and the object is the writes in order.
#[test]
fn threads_upload_parts_of_one_file_at_once() {
    use pintaildb_common::file_system::{FileSystem as _, OpenFlags};
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    let files = connection.statement_files();
    let handle = files
        .file_system
        .open("s3://bucket/together.bin", OpenFlags::WRITE_NEW, &*files.opener)
        .unwrap();
    // eight writes of 6 MiB, each a part of its own and some of the next
    const WRITE: usize = 6 << 20;
    let chunk = |index: usize| -> Vec<u8> { (0..WRITE).map(|at| ((index * 7 + at / 4096) % 251) as u8).collect() };
    server.behaviour.part_delay_ms.store(300, Ordering::SeqCst);
    std::thread::scope(|scope| {
        // in reverse, so that most wait for the writes before theirs
        for index in (0..8).rev() {
            let handle = &handle;
            scope.spawn(move || handle.write_at(&chunk(index), (index * WRITE) as u64).unwrap());
        }
    });
    handle.sync().unwrap();
    let b = &server.behaviour;
    assert!(
        b.most_parts_in_flight.load(Ordering::SeqCst) > 1,
        "parts went up one at a time"
    );
    assert_eq!(b.completed_uploads.load(Ordering::SeqCst), 1);
    let stored = server.files.lock().unwrap()["/bucket/together.bin"].clone();
    let expected: Vec<u8> = (0..8).flat_map(chunk).collect();
    assert!(stored == expected, "the object is not the writes in order");
    // a write after the file was finished
    assert!(
        handle
            .write_at(b"x", (8 * WRITE) as u64)
            .unwrap_err()
            .to_string()
            .contains("Cannot write to a finalized S3 upload")
    );
}

/// `ATTACH 's3://...'` (docs/OBJECT_STORAGE_DESIGN.md, 4f): a database file read from object storage, read-only
/// unless a mode is given, its blocks read with range requests: one C++ wrote, and a larger one.
#[test]
fn attaches_remote_database_files_read_only() {
    let dir = std::env::temp_dir().join(format!("pintail-s3-attach-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("big.pintaildb");
    {
        let database = Database::open(local.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(
                "CREATE TABLE t AS SELECT range AS i, 'value ' || range AS s FROM range(500000); \
                 CREATE VIEW v AS SELECT count(*) AS n FROM t; CHECKPOINT",
            )
            .unwrap();
    }
    let server = TestServer::start();
    server.put("bucket/db/big.pintaildb", std::fs::read(&local).unwrap());
    // (data/storage/block_size_16kb.db of the C++ baseline)
    server.put(
        "bucket/db/cpp.db",
        include_bytes!("fixtures/block_size_16kb.db").to_vec(),
    );
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();

    // C++'s file, of 16 KiB blocks
    connection
        .query("ATTACH 's3://bucket/db/cpp.db' AS cpp (TYPE PINTAILDB)")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT * FROM cpp.tbl"), "42");

    // a larger one: no mode given is read-only
    connection
        .query("ATTACH 's3://bucket/db/big.pintaildb' AS big")
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM big.t WHERE s LIKE '%7'"),
        "12500100000"
    );
    assert_eq!(text(&mut connection, "SELECT n FROM big.v"), "500000");
    assert_eq!(
        text(
            &mut connection,
            "SELECT readonly FROM pintaildb_databases() WHERE database_name = 'big'"
        ),
        "true"
    );
    assert!(
        error(&mut connection, "INSERT INTO big.t VALUES (1, 'x')").contains("read-only"),
        "a remote database takes no writes"
    );
    connection.query("DETACH big").unwrap();

    // read-write is the file system's refusal; a missing file is C++'s error
    assert!(
        error(
            &mut connection,
            "ATTACH 's3://bucket/db/big.pintaildb' AS rw (READ_WRITE)"
        )
        .contains("Cannot open an HTTP file for both reading and writing")
    );
    assert_eq!(
        error(&mut connection, "ATTACH 's3://bucket/db/none.pintaildb' AS none"),
        "IO Error: Cannot open database \"s3://bucket/db/none.pintaildb\" in read-only mode: database does not exist"
    );

    // over plain HTTP too
    let http = TestServer::start();
    http.put("db/big.pintaildb", std::fs::read(&local).unwrap());
    connection
        .query(&format!("ATTACH '{}' AS web", http.url("db/big.pintaildb")))
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT count(*) FROM web.t"), "500000");
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_database_blocks_are_cached_on_local_disk() {
    let dir = std::env::temp_dir().join(format!("pintail-remote-block-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, step: u64| {
        let path = dir.join(name);
        let database = Database::open(path.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT range * {step} AS i, 'value ' || range AS s FROM range(300000); CHECKPOINT"
            ))
            .unwrap();
        drop((connection, database));
        std::fs::read(&path).unwrap()
    };
    let server = TestServer::start();
    server.put("db/x.pintaildb", write("one.pintaildb", 1));
    let url = server.url("db/x.pintaildb");
    let cache = dir.join("cache");
    let gets = || server.behaviour.gets.load(Ordering::SeqCst);
    // a new instance each time, as a later process: nothing of the file in memory
    let scan = |settings: &str| {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        if !settings.is_empty() {
            connection.query(settings).unwrap();
        }
        connection.query(&format!("ATTACH '{url}' AS r")).unwrap();
        let before = gets();
        let sum = text(&mut connection, "SELECT sum(i) FROM r.t WHERE s LIKE '%7'");
        (sum, gets() - before)
    };
    let on = format!("SET remote_block_cache_directory = '{}'", cache.display());

    // off by default: every instance reads the blocks from the server
    let (sum, first) = scan("");
    assert_eq!(sum, "4500060000");
    assert!(first > 0);
    assert!(scan("").1 > 0);
    assert!(!cache.exists());
    // on: the first instance reads them from the server and keeps them; the next reads none
    let (cached, read) = scan(&on);
    assert_eq!(cached, sum);
    assert!(read > 0);
    assert_eq!(scan(&on), (sum.clone(), 0));
    // a folder for each version of a file, beside the count of their bytes
    let folder_paths = || -> Vec<std::path::PathBuf> {
        std::fs::read_dir(cache.join("pintaildb_remote_blocks"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect()
    };
    let folders = || folder_paths().len();
    assert_eq!(folders(), 1);

    // a block damaged on disk is read from the server again, and kept again
    let folder = folder_paths().remove(0);
    let mut damaged = 0;
    for entry in std::fs::read_dir(&folder).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() != "meta" {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[100] ^= 0xff;
            std::fs::write(&path, bytes).unwrap();
            damaged += 1;
        }
    }
    assert!(damaged > 0);
    let (again, read) = scan(&on);
    assert_eq!(again, sum);
    assert!(read > 0, "the damaged blocks are read from the server");
    assert_eq!(scan(&on), (sum.clone(), 0));

    // the file changes: its new version is read from the server, not the old one's blocks, and replaces them
    server.put("db/x.pintaildb", write("two.pintaildb", 2));
    server
        .behaviour
        .etags
        .lock()
        .unwrap()
        .insert("/db/x.pintaildb".to_string(), "\"v2\"".to_string());
    let (changed, read) = scan(&on);
    assert_eq!(changed, "9000120000");
    assert!(read > 0);
    assert_eq!(folders(), 1);
    assert_eq!(scan(&on), (changed.clone(), 0));

    // turned off again, it is not read
    assert!(scan(&format!("{on}; SET remote_block_cache_directory = ''")).1 > 0);

    // a file with neither an ETag nor a modification time is not cached: a change to it could not be seen
    server.behaviour.no_validators.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_dir_all(&cache);
    assert!(scan(&on).1 > 0);
    assert!(scan(&on).1 > 0);
    assert!(!cache.join("pintaildb_remote_blocks").exists() || folders() == 0);
    server.behaviour.no_validators.store(false, Ordering::SeqCst);

    // a limit too small for the file caches what fits, and reads the rest from the server
    let small = format!("{on}; SET remote_block_cache_max_size = '300KiB'");
    let _ = std::fs::remove_dir_all(&cache);
    assert!(scan(&small).1 > 0);
    let read = scan(&small).1;
    assert!(read > 0, "the blocks past the limit are read from the server");
    let kept = folder_paths()
        .iter()
        .map(|folder| std::fs::read_dir(folder).unwrap().count())
        .sum::<usize>();
    assert!(kept > 1, "what fits is kept: {kept} files");

    // the settings as SET shows them
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT current_setting('remote_block_cache_directory')"
        ),
        ""
    );
    let shown = text(&mut connection, "SELECT current_setting('remote_block_cache_max_size')");
    assert_eq!(shown, "9.3 GiB");
    connection.query("SET remote_block_cache_max_size = '1GB'").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT current_setting('remote_block_cache_max_size')"),
        "953.6 MiB"
    );
    assert!(error(&mut connection, "SET remote_block_cache_max_size = 'lots'").contains("Memory must have a number"));
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_log_of_a_remote_database_is_cached_on_local_disk() {
    let dir = std::env::temp_dir().join(format!("pintail-remote-wal-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.pintaildb");
    let log = dir.join("x.pintaildb.wal");
    // a checkpointed row, then rows only the log has, and more of them, with the database file the same
    let (file, data, grown) = {
        let database = Database::open(path.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        let mut run = |sql: &str| {
            connection.query(sql).unwrap();
            std::fs::read(&log).unwrap_or_default()
        };
        run("CREATE TABLE t (i BIGINT, s VARCHAR); INSERT INTO t VALUES (-1, 'x'); CHECKPOINT");
        let data = run("INSERT INTO t SELECT i, md5(i::VARCHAR) FROM range(5000) r(i)");
        let grown = run("INSERT INTO t SELECT i, md5(i::VARCHAR) FROM range(5000, 10000) r(i)");
        (std::fs::read(&path).unwrap(), data, grown)
    };
    let size = data.len();
    assert!(size > 100_000 && grown.len() > size, "{size}, {}", grown.len());
    let server = TestServer::start();
    server.put("db/x.pintaildb", file);
    server.put("db/x.pintaildb.wal", data);
    let url = server.url("db/x.pintaildb");
    let cache = dir.join("cache");
    // the rows a new instance finds, and the bytes it got from the server
    let bytes = || server.behaviour.body_bytes.load(Ordering::SeqCst);
    let open = |on: bool| {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        if on {
            connection
                .query(&format!("SET remote_block_cache_directory = '{}'", cache.display()))
                .unwrap();
        }
        let before = bytes();
        connection.query(&format!("ATTACH '{url}' AS r")).unwrap();
        let found = text(&mut connection, "SELECT count(*) || ' ' || sum(i) FROM r.t");
        (found, bytes() - before)
    };
    let expected = "5001 12497499";
    for on in [false, true] {
        let (found, read) = open(on);
        assert_eq!(found, expected);
        assert!(read > size);
    }
    let (found, read) = open(true);
    assert_eq!(found, expected);
    assert!(read < size, "the log is not read again: {read} of {size}");

    // a copy cut short would replay as a log a crash cut off, without its last rows: it is read again
    let folder = std::fs::read_dir(cache.join("pintaildb_remote_blocks"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let cached = folder.join("wal");
    let whole = std::fs::read(&cached).unwrap();
    std::fs::write(&cached, &whole[..whole.len() / 2]).unwrap();
    let (found, read) = open(true);
    assert_eq!(found, expected);
    assert!(read > size);
    assert_eq!(std::fs::read(&cached).unwrap(), whole);

    // the log grows, its database file the same: the new log is read, and takes the old one's place
    let larger = grown.len();
    server.put("db/x.pintaildb.wal", grown);
    let (found, read) = open(true);
    assert_eq!(found, "10001 49994999");
    assert!(read > larger);
    let (found, read) = open(true);
    assert_eq!(found, "10001 49994999");
    assert!(read < size, "{read}");
    // so is one of the same size with another ETag
    server
        .behaviour
        .etags
        .lock()
        .unwrap()
        .insert("/db/x.pintaildb.wal".to_string(), "\"v2\"".to_string());
    assert!(open(true).1 > larger);
    assert!(open(true).1 < size);

    // the log is emptied: the cached one is not replayed
    server.put("db/x.pintaildb.wal", Vec::new());
    assert_eq!(open(true).0, "1 -1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_disk_cache_of_remote_databases_is_listed() {
    let dir = std::env::temp_dir().join(format!("pintail-remote-cache-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.pintaildb");
    let server = TestServer::start();
    // of the file as it is served: closing the database checkpoints it
    let size;
    {
        let database = Database::open(path.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT range AS i FROM range(1000); CHECKPOINT; INSERT INTO t VALUES (-1)")
            .unwrap();
        let file = std::fs::read(&path).unwrap();
        size = file.len();
        server.put("a.pintaildb", file.clone());
        server.put("b.pintaildb", file);
        let log = std::fs::read(dir.join("x.pintaildb.wal")).unwrap();
        server.put("b.pintaildb.wal", log);
    }
    let cache = dir.join("cache");
    let on = format!("SET remote_block_cache_directory = '{}'", cache.display());
    let connect = |sql: &str| {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection.query(sql).unwrap();
        (database, connection)
    };
    let count = "SELECT count(*) FROM pintaildb_remote_block_cache()";
    let paths = "SELECT string_agg(path, ' ' ORDER BY path) FROM pintaildb_remote_block_cache()";
    let (a, b) = (server.url("a.pintaildb"), server.url("b.pintaildb"));
    {
        // nothing while the cache is off, or empty
        let (_database, mut connection) = connect("SELECT 1");
        assert_eq!(text(&mut connection, count), "0");
        connection.query(&on).unwrap();
        assert_eq!(text(&mut connection, count), "0");
        for (url, name) in [(&a, "a"), (&b, "b")] {
            connection.query(&format!("ATTACH '{url}' AS {name}")).unwrap();
            text(&mut connection, &format!("SELECT sum(i) FROM {name}.t"));
        }
        assert_eq!(text(&mut connection, paths), format!("{a} {b}"));
        // a's has no log; the sizes are those of the files in their folders
        assert_eq!(
            text(
                &mut connection,
                &format!(
                    "SELECT string_agg(concat_ws(',', etag, file_size = {size}, blocks > 0, \
                     block_bytes = blocks * 262144, log_bytes > 0, last_used > now() - INTERVAL 1 HOUR, \
                     starts_with(directory, '{}')), ' ' ORDER BY path) FROM pintaildb_remote_block_cache()",
                    cache.display()
                )
            ),
            "\"v1\",true,true,true,false,true,true \"v1\",true,true,true,true,true,true"
        );
    }
    // a later instance lists them all, right after the SET
    let (_database, mut connection) = connect(&on);
    assert_eq!(text(&mut connection, paths), format!("{a} {b}"));
    // without external access, only the files it has attached: the folder may be shared
    connection
        .query(&format!("ATTACH '{a}' AS a; SET enable_external_access = false"))
        .unwrap();
    assert_eq!(text(&mut connection, paths), a);
    drop((connection, _database));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_open_remote_database_takes_new_keys_when_s3_refuses_its_own() {
    let dir = std::env::temp_dir().join(format!("pintail-s3-rotate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("sales.pintaildb");
    {
        let database = Database::open(local.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        for table in ["a", "b", "c", "d"] {
            connection
                .query(&format!(
                    "CREATE TABLE {table} AS SELECT hash(range) AS i FROM range(200000)"
                ))
                .unwrap();
        }
        connection.query("CHECKPOINT").unwrap();
    }
    let server = TestServer::start();
    server.put("bucket/sales.pintaildb", std::fs::read(&local).unwrap());
    let accept = |key: &str| {
        *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
            key_id: key.into(),
            secret: format!("{key} secret"),
            region: "eu-west-1".into(),
        });
    };
    accept("one");
    let settings = vec![
        ("s3_access_key_id".to_string(), Value::varchar("one")),
        ("s3_secret_access_key".to_string(), Value::varchar("one secret")),
        ("s3_session_token".to_string(), Value::varchar("token one")),
        ("s3_region".to_string(), Value::varchar("eu-west-1")),
        (
            "s3_endpoint".to_string(),
            Value::varchar(format!("127.0.0.1:{}", server.port)),
        ),
        ("s3_use_ssl".to_string(), Value::boolean(false)),
        ("s3_url_style".to_string(), Value::varchar("path")),
    ];
    let secret = |key: &str, token: Option<&str>| {
        let mut values = vec![
            ("key_id".to_string(), Value::varchar(key)),
            ("secret".to_string(), Value::varchar(format!("{key} secret"))),
        ];
        values.extend(token.map(|token| ("session_token".to_string(), Value::varchar(token))));
        pintaildb::SecretValues {
            secret_type: "s3".into(),
            values,
            ..Default::default()
        }
    };
    // what the next refresh gives
    let now = std::sync::Arc::new(std::sync::Mutex::new(None));
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh: pintaildb::RemoteSecretRefresh = {
        let (now, asked) = (now.clone(), asked.clone());
        std::sync::Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
            now.lock().unwrap().clone()
        })
    };
    let path = "s3://bucket/sales.pintaildb";
    let database = Database::open_remote_with(
        path,
        true,
        pintaildb::RemoteAccess {
            settings,
            secret: None,
            refresh: Some(refresh),
        },
    )
    .unwrap();
    let mut connection = database.connect().unwrap();
    // the session tokens of the requests a statement sends, the last one's
    let token = || {
        let requests = server.behaviour.requests.lock().unwrap();
        let last = requests.last().unwrap();
        last.1
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-amz-security-token"))
            .map(|(_, value)| value.clone())
    };
    // hashes do not compress: each table has blocks of its own, which are not read with another's
    let sum = |table: &str| format!("SELECT sum(i) FROM {table}");
    let expected = text(&mut connection, "SELECT sum(hash(range)) FROM range(200000)");
    assert_eq!(text(&mut connection, &sum("a")), expected);
    assert_eq!(token().as_deref(), Some("token one"));
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    // refused, with no other keys to be had, or the same: S3's refusal
    accept("two");
    for same in [None, Some(secret("one", Some("token one")))] {
        now.lock().unwrap().clone_from(&same);
        let refused = error(&mut connection, &sum("b"));
        assert!(refused.contains("HTTP 403"), "{refused}");
    }
    // the next keys have no session token: the old one is not sent with them
    *now.lock().unwrap() = Some(secret("two", None));
    assert_eq!(text(&mut connection, &sum("b")), expected);
    assert_eq!(token(), None);
    let before = asked.load(Ordering::SeqCst);
    assert_eq!(text(&mut connection, &sum("c")), expected);
    assert_eq!(asked.load(Ordering::SeqCst), before, "the new keys are kept");
    // and again, where S3 says the token expired with a 400
    accept("three");
    *server.behaviour.stale_key_code.lock().unwrap() = Some("ExpiredToken".into());
    *now.lock().unwrap() = Some(secret("three", Some("token three")));
    assert_eq!(text(&mut connection, &sum("d")), expected);
    assert_eq!(token().as_deref(), Some("token three"));
    drop((connection, database));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opens_remote_databases_with_their_own_credentials() {
    let dir = std::env::temp_dir().join(format!("pintail-s3-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("sales.pintaildb");
    {
        let database = Database::open(local.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT range AS i FROM range(100000); CHECKPOINT")
            .unwrap();
    }
    let server = TestServer::start();
    server.put("bucket/sales.pintaildb", std::fs::read(&local).unwrap());
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let settings = vec![
        ("s3_region".to_string(), Value::varchar("eu-west-1")),
        (
            "s3_endpoint".to_string(),
            Value::varchar(format!("127.0.0.1:{}", server.port)),
        ),
        ("s3_use_ssl".to_string(), Value::boolean(false)),
        ("s3_url_style".to_string(), Value::varchar("path")),
        ("s3_access_key_id".to_string(), Value::varchar("key")),
        ("s3_secret_access_key".to_string(), Value::varchar("secret")),
    ];
    let mut wrong = settings.clone();
    wrong[4].1 = Value::varchar("other");
    let database = Database::open_remote("s3://bucket/sales.pintaildb", true, settings).unwrap();
    assert!(database.is_read_only());
    let mut connection = database.connect().unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM t"), "4999950000");
    assert_eq!(text(&mut connection, "SELECT current_database()"), "sales");
    // the database's credentials are its file's: a statement has none of them
    connection
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'eu-west-1'",
            server.port
        ))
        .unwrap();
    let refused = error(&mut connection, "SELECT count(*) FROM 's3://bucket/sales.csv'");
    // unsigned, the request is refused (the test server says 400 where S3 says 403)
    assert!(
        refused.contains("error reading 's3://bucket/sales.csv' (HTTP 4"),
        "a statement reads S3 with its own credentials: {refused}"
    );
    let stats = database.remote_stats();
    let ok = stats.requests_ok.load(Ordering::Relaxed);
    assert!(ok >= 2, "a HEAD and the blocks: {ok}");
    assert!(stats.bytes_read.load(Ordering::Relaxed) > 0);
    assert!(
        stats.requests_failed.load(Ordering::Relaxed) >= 1,
        "the refused statement"
    );
    assert!(
        error(&mut connection, "INSERT INTO t VALUES (1)").contains("read-only"),
        "a remote database takes no writes"
    );
    // with a key S3 does not know it is S3's refusal, not a database that is not there
    let refused = Database::open_remote("s3://bucket/sales.pintaildb", true, wrong)
        .err()
        .unwrap()
        .to_string();
    assert!(refused.contains("HTTP 403"), "{refused}");
    // Database::open of a public HTTP file needs no settings
    let http = TestServer::start();
    http.put("sales.pintaildb", std::fs::read(&local).unwrap());
    let web = Database::open(http.url("sales.pintaildb"), true).unwrap();
    assert_eq!(text(&mut web.connect().unwrap(), "SELECT count(*) FROM t"), "100000");
    drop((connection, database, web));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_text_and_read_blob_read_remote_files() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/notes/a.txt", b"hello from s3".to_vec());
    server.put("bucket/notes/b.txt", b"second".to_vec());
    server.put("bucket/bin/x.bin", vec![0, 159, 146, 150]);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT content || '|' || size || '|' || last_modified FROM read_text('s3://bucket/notes/a.txt')"
        ),
        "hello from s3|13|2015-10-21 07:28:00+00"
    );
    // a glob, listed from the bucket
    assert_eq!(
        text(
            &mut connection,
            "SELECT string_agg(filename || '=' || content, ',' ORDER BY filename) FROM read_text('s3://bucket/notes/*.txt')"
        ),
        "s3://bucket/notes/a.txt=hello from s3,s3://bucket/notes/b.txt=second"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT content::VARCHAR FROM read_blob('s3://bucket/bin/x.bin')"
        ),
        "\\x00\\x9F\\x92\\x96"
    );
    // not UTF-8: C++'s error
    assert!(
        error(&mut connection, "SELECT * FROM read_text('s3://bucket/bin/x.bin')")
            .contains("could not read content of file 's3://bucket/bin/x.bin' as valid UTF-8 encoded text")
    );
    // over HTTP too
    let http = TestServer::start();
    http.put("hello.txt", b"plain http".to_vec());
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT content FROM read_text('{}')", http.url("hello.txt"))
        ),
        "plain http"
    );
}

#[test]
fn retries_what_s3_says_to_retry() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/a.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); SET http_retry_wait_ms = 1",
            server.port
        ))
        .unwrap();
    let b = &server.behaviour;
    // S3's 400 RequestTimeout is tried again (`HTTPFSUtil::ShouldRetry`), up to `http_retries`
    b.time_out_next.store(3, Ordering::SeqCst);
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"), "3");
    assert_eq!(b.time_out_next.load(Ordering::SeqCst), 0);
    b.time_out_next.store(100, Ordering::SeqCst);
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(
        message.contains("400") && message.contains("RequestTimeout"),
        "{message}"
    );
    b.time_out_next.store(0, Ordering::SeqCst);
    // a completion answered with a 200 that is S3's InternalError is sent again (`retry_received_response`)
    let copy = "COPY (SELECT range AS i, 'row number ' || range AS s FROM range(400000)) TO 's3://bucket/big.csv'";
    b.fail_completions.store(2, Ordering::SeqCst);
    connection.query(copy).unwrap();
    assert_eq!(b.fail_completions.load(Ordering::SeqCst), 0);
    assert_eq!(b.completed_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/big.csv'"),
        "400000"
    );
    // until the retries run out: C++'s error, and the upload aborted
    b.fail_completions.store(100, Ordering::SeqCst);
    let message = error(&mut connection, &copy.replace("big.csv", "big2.csv"));
    assert!(
        message.contains("S3 multipart upload completion for \"s3://bucket/big2.csv\" failed: InternalError"),
        "{message}"
    );
    assert_eq!(b.completed_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(b.aborted_uploads.load(Ordering::SeqCst), 1);
}

#[test]
fn an_analyzed_plan_shows_the_requests_to_http_and_s3() {
    let server = TestServer::start();
    server.put("bucket/a.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let plan = |connection: &mut pintaildb::Connection, sql: &str| {
        let result = connection.query(&format!("EXPLAIN ANALYZE {sql}")).unwrap();
        result.value(1, 0).try_to_string().unwrap()
    };
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); CREATE TABLE t AS SELECT range AS i FROM range(10); \
             SET enable_external_file_cache = false; SET http_retry_wait_ms = 1",
            server.port
        ))
        .unwrap();
    // nothing before a connection's first request
    assert!(!plan(&mut connection, "SELECT sum(i) FROM t").contains("HTTP Stats"));
    let http = format!("SELECT sum(i) FROM read_csv('{}')", server.url("bucket/a.csv"));
    let statements = [
        "COPY t TO 's3://bucket/t.parquet'",
        "SELECT sum(i) FROM 's3://bucket/t.parquet'",
        "SELECT sum(i) FROM 's3://bucket/*.csv'",
        http.as_str(),
        "COPY (SELECT range AS i, 'row number ' || range AS s FROM range(400000)) TO 's3://bucket/big.csv'",
        "SELECT sum(i) FROM t",
    ];
    for (index, sql) in statements.iter().enumerate() {
        // an attempt that fails counts too
        server
            .behaviour
            .time_out_next
            .store(usize::from(index == 2), Ordering::SeqCst);
        server.behaviour.requests.lock().unwrap().clear();
        server.behaviour.body_bytes.store(0, Ordering::SeqCst);
        let plan = plan(&mut connection, sql);
        let seen = server.behaviour.requests.lock().unwrap().clone();
        for method in ["HEAD", "GET", "PUT", "POST", "DELETE"] {
            let sent = seen.iter().filter(|(sent, _)| sent == method).count();
            assert!(
                plan.contains(&format!(" #{method}: {sent} ")),
                "{sql} sent {sent} {method}\n{plan}"
            );
        }
        if *sql == http {
            let received = server.behaviour.body_bytes.load(Ordering::SeqCst);
            assert!(plan.contains(&format!(" in: {received} bytes ")), "{received} {plan}");
        }
    }
    // the query reads no remote file, but the connection has: the box stays, as in C++
    let local = plan(&mut connection, "SELECT sum(i) FROM t");
    let expected = [
        "┌─────────────────────────────────────┐",
        "│┌───────────────────────────────────┐│",
        "││         HTTPFS HTTP Stats         ││",
        "││                                   ││",
        "││            in: 0 bytes            ││",
        "││            out: 0 bytes           ││",
        "││              #HEAD: 0             ││",
        "││              #GET: 0              ││",
        "││              #PUT: 0              ││",
        "││              #POST: 0             ││",
        "││             #DELETE: 0            ││",
        "││            #OPTIONS: 0            ││",
        "│└───────────────────────────────────┘│",
        "└─────────────────────────────────────┘",
    ];
    assert_eq!(
        local.lines().take(expected.len()).collect::<Vec<_>>(),
        expected,
        "{local}"
    );
    // the counters are the connection's own
    let mut other = database.connect().unwrap();
    assert!(!plan(&mut other, "SELECT sum(i) FROM t").contains("HTTP Stats"));
}

#[test]
fn the_metadata_cache_spares_head_requests() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    for name in ["a", "b", "c"] {
        server.put(&format!("bucket/csv/{name}.csv"), b"i\n1\n2\n".to_vec());
    }
    // unsigned requests: a server of its own
    let http = TestServer::start();
    http.put("plain.csv", b"i\n1\n2\n3\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    let heads = || server.behaviour.heads.load(Ordering::SeqCst);
    // the listing of a glob says what a HEAD would: no HEAD for its files, and their times are the same
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/csv/*.csv'"), "9");
    assert_eq!(heads(), 0, "HEADs after a glob");
    assert_eq!(
        text(
            &mut connection,
            "SELECT string_agg(DISTINCT last_modified::VARCHAR) FROM read_text('s3://bucket/csv/*.csv')"
        ),
        "2015-10-21 07:28:00+00"
    );
    assert_eq!(heads(), 0, "HEADs after read_text of a glob");
    // a file named outright: a query asks once, however often it opens the file; the next query asks again
    let url = http.url("plain.csv");
    let heads = || http.behaviour.heads.load(Ordering::SeqCst);
    let query = format!("SELECT (SELECT sum(i) FROM '{url}') + (SELECT count(*) FROM '{url}')");
    assert_eq!(text(&mut connection, &query), "9");
    let once = heads();
    assert_eq!(once, 1, "HEADs of one query");
    assert_eq!(text(&mut connection, &query), "9");
    assert_eq!(heads(), 2 * once);
    // the database's cache keeps it across queries, while `enable_http_metadata_cache` is set
    connection.query("SET enable_http_metadata_cache = true").unwrap();
    assert_eq!(text(&mut connection, &query), "9");
    assert_eq!(text(&mut connection, &query), "9");
    assert_eq!(heads(), 3 * once);
    connection.query("RESET enable_http_metadata_cache").unwrap();
    assert_eq!(text(&mut connection, &query), "9");
    assert_eq!(heads(), 4 * once);
    // a write drops what the cache knew of the object
    let heads = || server.behaviour.heads.load(Ordering::SeqCst);
    connection.query("SET enable_http_metadata_cache = true").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/csv/a.csv'"),
        "2"
    );
    let before = heads();
    connection
        .query("COPY (SELECT range AS i FROM range(5)) TO 's3://bucket/csv/a.csv' (HEADER)")
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/csv/a.csv'"),
        "5"
    );
    assert!(heads() > before, "the object written is asked for again");
}

#[test]
fn a_file_that_changed_since_it_was_opened_is_an_error() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/a.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); SET enable_http_metadata_cache = true",
            server.port
        ))
        .unwrap();
    let query = "SELECT sum(i) FROM 's3://bucket/a.csv'";
    assert_eq!(text(&mut connection, query), "3");
    // the object changes; the database's cache still has the old ETag, which the read asks for
    server.put("bucket/a.csv", b"i\n1\n2\n3\n".to_vec());
    server
        .behaviour
        .etags
        .lock()
        .unwrap()
        .insert("/bucket/a.csv".to_string(), "\"v2\"".to_string());
    assert_eq!(
        error(&mut connection, query),
        "HTTP Error: ETag on reading file \"s3://bucket/a.csv\" changed after it was opened: the server rejected \"v1\""
    );
    // the error dropped the cache's entry: the next query opens the new version
    assert_eq!(text(&mut connection, query), "6");
    // with the check off, the stale entry is read as it is
    server.put("bucket/a.csv", b"i\n1\n2\n3\n4\n".to_vec());
    server
        .behaviour
        .etags
        .lock()
        .unwrap()
        .insert("/bucket/a.csv".to_string(), "\"v3\"".to_string());
    connection.query("SET unsafe_disable_etag_checks = true").unwrap();
    assert!(connection.query(query).is_ok());
}

#[test]
fn a_remote_scan_reads_adjacent_blocks_at_once() {
    let dir = std::env::temp_dir().join(format!("pintail-s3-prefetch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("big.pintaildb");
    {
        let database = Database::open(local.to_str().unwrap(), false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(
                "CREATE TABLE t AS SELECT range AS i, 'value ' || range AS s, range % 1000 AS k FROM range(1000000); \
                 CHECKPOINT",
            )
            .unwrap();
    }
    let query = "SELECT sum(i) + sum(k) + sum(length(s)) FROM t";
    let expected = {
        let database = Database::open(local.to_str().unwrap(), true).unwrap();
        text(&mut database.connect().unwrap(), query)
    };
    // a local file prefetched when the setting says so reads the same
    for mode in ["ALWAYS_PREFETCH", "DEBUG_FORCE_ALWAYS"] {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "SET storage_block_prefetch = '{mode}'; ATTACH '{}' AS big (READ_ONLY); USE big",
                local.display()
            ))
            .unwrap();
        assert_eq!(text(&mut connection, query), expected, "{mode}");
    }
    // The blocks the query reads: those of the table's data. The file has one more, of metadata, that ATTACH reads.
    let blocks = {
        let database = Database::open(local.to_str().unwrap(), true).unwrap();
        let count = text(
            &mut database.connect().unwrap(),
            "SELECT count(DISTINCT block_id) FROM pragma_storage_info('t') WHERE block_id >= 0",
        );
        count.trim().parse::<usize>().unwrap()
    };
    let file = std::fs::read(&local).unwrap();
    let server = TestServer::start();
    server.put("big.pintaildb", file);
    let database = Database::open(server.url("big.pintaildb"), true).unwrap();
    let mut connection = database.connect().unwrap();
    let before = server.behaviour.gets.load(Ordering::SeqCst);
    assert_eq!(text(&mut connection, query), expected);
    let gets = server.behaviour.gets.load(Ordering::SeqCst) - before;
    // one GET per block read would be at least `blocks` (35 without prefetch, 21 with)
    assert!(gets < blocks, "{gets} GETs for {blocks} blocks");
    // the same again: from memory
    let before = server.behaviour.gets.load(Ordering::SeqCst);
    text(&mut connection, "SELECT sum(i) FROM t");
    assert_eq!(
        server.behaviour.gets.load(Ordering::SeqCst),
        before,
        "the blocks are cached"
    );
    drop((connection, database));
    // `storage_block_prefetch`: the GETs of attaching the file and of the scan, for each value
    let url = server.url("big.pintaildb");
    let measure = |mode: &str| {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!("SET storage_block_prefetch = '{mode}'"))
            .unwrap();
        let before = server.behaviour.gets.load(Ordering::SeqCst);
        connection
            .query(&format!("ATTACH '{url}' AS big (READ_ONLY); USE big"))
            .unwrap();
        let attached = server.behaviour.gets.load(Ordering::SeqCst);
        assert_eq!(text(&mut connection, query), expected, "{mode}");
        let scanned = server.behaviour.gets.load(Ordering::SeqCst);
        (attached - before, scanned - attached)
    };
    let never = measure("NEVER");
    let remote_only = measure("remote_only");
    let forced = measure("DEBUG_FORCE_ALWAYS");
    eprintln!("GETs (attach, scan): NEVER {never:?}, REMOTE_ONLY {remote_only:?}, DEBUG_FORCE_ALWAYS {forced:?}");
    // At least one GET per block: more where two threads fetch the same block at once, as on 8 cores
    assert!(
        never.1 >= blocks,
        "NEVER reads each block alone: {never:?} for {blocks} blocks"
    );
    assert!(remote_only.1 < blocks, "{remote_only:?}");
    assert!(remote_only.0 <= never.0, "{remote_only:?} {never:?}");
    assert!(forced.1 < blocks, "{forced:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server that answers a range with the whole file (`ReadAtWithFallback`): for `http(s)://` the file goes in the
/// query's downloads, which every handle of it shares, with C++'s warning; an S3 handle does not fall back.
#[test]
fn a_server_that_ignores_ranges_is_downloaded_once_a_query() {
    let dir = std::env::temp_dir().join(format!("pintail-ignored-ranges-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(20000)) TO '{}' (ROW_GROUP_SIZE 5000)",
            local.display()
        ))
        .unwrap();
    let data = std::fs::read(&local).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let http = TestServer::start();
    http.put("t.parquet", data.clone());
    http.put("bucket/t.parquet", data.clone());
    let b = http.behaviour.clone();
    b.ignore_ranges.store(true, Ordering::SeqCst);
    let counts = || (b.heads.swap(0, Ordering::SeqCst), b.gets.swap(0, Ordering::SeqCst));
    let warnings = |connection: &mut pintaildb::Connection| {
        let result = connection
            .query("SELECT message FROM pintaildb_logs() WHERE log_level = 'WARNING'")
            .unwrap();
        let messages: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        connection.query("CALL truncate_pintaildb_logs()").unwrap();
        messages
    };
    connection.query("SET enable_logging = true").unwrap();
    let url = http.url("t.parquet");
    // the query opens the file twice: the first read gets it whole, and the rest of the query reads that
    let query = format!("SELECT (SELECT sum(i) FROM '{url}') + (SELECT count(*) FROM '{url}')");
    let expected = ((0..20000u64).sum::<u64>() + 20000).to_string();
    assert_eq!(text(&mut connection, &query), expected);
    assert_eq!(counts(), (1, 1));
    assert_eq!(
        warnings(&mut connection),
        [format!(
            "Falling back to full file download for file '{url}': the server does not support HTTP range requests. \
             Performance and memory usage are potentially degraded."
        )]
    );
    // the next query gets it again
    assert_eq!(text(&mut connection, &query), expected);
    assert_eq!(counts(), (1, 1));
    warnings(&mut connection);

    // without the fallback, C++'s error
    connection.query("SET auto_fallback_to_full_download = false").unwrap();
    let range_error = "Content-Length from server mismatches requested range, server may not support range \
                       requests. You can try to resolve this by enabling `SET force_download=true`";
    let message = error(&mut connection, &query);
    assert!(message.contains(range_error), "{message}");
    connection.query("RESET auto_fallback_to_full_download").unwrap();
    counts();

    // a whole file of another size than the HEAD said (the database's metadata cache knows the file as it was)
    connection
        .query("SET enable_http_metadata_cache = true; SET unsafe_disable_etag_checks = true")
        .unwrap();
    assert_eq!(text(&mut connection, &query), expected);
    let mut longer = data.clone();
    longer.extend_from_slice(b"more");
    http.put("t.parquet", longer.clone());
    let message = error(&mut connection, &query);
    assert!(
        message.contains(&format!(
            "The size reported by HEAD for '{url}' was {} bytes, but the full GET downloaded {} bytes. You can try \
             to resolve this by enabling `SET force_download=true`",
            data.len(),
            longer.len()
        )),
        "{message}"
    );
    connection
        .query("RESET enable_http_metadata_cache; RESET unsafe_disable_etag_checks")
        .unwrap();

    // an S3 handle does not fall back: C++'s error
    connection
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'",
            http.port
        ))
        .unwrap();
    let message = error(&mut connection, "SELECT count(*) FROM 's3://bucket/t.parquet'");
    assert!(message.contains(range_error), "{message}");
    // with `force_download` it is read whole, as a download needs no range
    connection.query("SET force_download = true").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM 's3://bucket/t.parquet'"),
        "20000"
    );
}

#[test]
fn force_download_gets_a_file_whole_with_one_request() {
    let dir = std::env::temp_dir().join(format!("pintail-force-download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(20000)) TO '{}' (ROW_GROUP_SIZE 5000)",
            local.display()
        ))
        .unwrap();
    let data = std::fs::read(&local).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let http = TestServer::start();
    http.put("t.parquet", data.clone());
    let b = http.behaviour.clone();
    let counts = || {
        (
            b.heads.swap(0, Ordering::SeqCst),
            b.gets.swap(0, Ordering::SeqCst),
            b.body_bytes.swap(0, Ordering::SeqCst),
        )
    };
    let url = http.url("t.parquet");
    // the query opens the file twice
    let query = format!("SELECT (SELECT sum(i) FROM '{url}') + (SELECT count(*) FROM '{url}')");
    let expected = (0..20000u64).sum::<u64>() + 20000;
    // by ranges: a HEAD, and a GET for each part read
    assert_eq!(text(&mut connection, &query), expected.to_string());
    let (heads, gets, _) = counts();
    assert_eq!(heads, 1);
    assert!(gets > 1, "{gets} GETs by ranges");
    // `force_download`: no HEAD, and one GET of the whole file, which the query's handles share
    connection.query("SET force_download = true").unwrap();
    assert_eq!(text(&mut connection, &query), expected.to_string());
    assert_eq!(counts(), (0, 1, data.len()));
    // the next query downloads it again
    assert_eq!(text(&mut connection, &query), expected.to_string());
    assert_eq!(counts(), (0, 1, data.len()));
    // a file that is not there is the GET's 404
    let missing = http.url("missing.parquet");
    let message = error(&mut connection, &format!("SELECT * FROM '{missing}'"));
    assert!(
        message.contains(&format!("HTTP GET error on '{missing}' (HTTP 404 Not Found)")),
        "{message}"
    );
    counts();
    // `force_download_threshold`: a file smaller than it is downloaded whole after its HEAD
    connection.query("RESET force_download").unwrap();
    connection
        .query(&format!("SET force_download_threshold = {}", data.len() + 1))
        .unwrap();
    assert_eq!(text(&mut connection, &query), expected.to_string());
    assert_eq!(counts(), (1, 1, data.len()));
    connection
        .query(&format!("SET force_download_threshold = {}", data.len()))
        .unwrap();
    assert_eq!(text(&mut connection, &query), expected.to_string());
    let (heads, gets, _) = counts();
    assert_eq!(heads, 1);
    assert!(gets > 1, "{gets} GETs by ranges for a file of the threshold's size");
    connection.query("RESET force_download_threshold").unwrap();
    // and S3 objects
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/t.parquet", data.clone());
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); SET force_download = true",
            server.port
        ))
        .unwrap();
    let query = "SELECT (SELECT sum(i) FROM 's3://bucket/t.parquet') + (SELECT count(*) FROM 's3://bucket/t.parquet')";
    assert_eq!(text(&mut connection, query), expected.to_string());
    let b = &server.behaviour;
    assert_eq!(b.heads.load(Ordering::SeqCst), 0);
    assert_eq!(b.gets.load(Ordering::SeqCst), 1);
    assert_eq!(b.body_bytes.load(Ordering::SeqCst), data.len());
}

#[test]
fn s3_version_id_pinning_reads_the_version_a_file_was_opened_at() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/v.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_version_id_pinning = true; SET enable_http_metadata_cache = true",
            server.port
        ))
        .unwrap();
    let query = "SELECT sum(i) FROM 's3://bucket/v.csv'";
    assert_eq!(text(&mut connection, query), "3");
    // overwritten (the same size, the same ETag): the database's cache keeps version v1, which reads ask for by
    // `versionId`, signed
    server.put("bucket/v.csv", b"i\n5\n6\n".to_vec());
    assert_eq!(text(&mut connection, query), "3");
    // without pinning, and without the cache, the latest version
    connection
        .query("SET s3_version_id_pinning = false; SET enable_http_metadata_cache = false")
        .unwrap();
    assert_eq!(text(&mut connection, query), "11");
}

#[test]
fn gcs_reads_check_the_generation_they_opened() {
    let server = TestServer::start();
    server.put("bucket/g.csv", b"i\n1\n2\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    let port = server.port;
    connection
        .query(&format!(
            "CREATE SECRET g (TYPE gcs, KEY_ID 'key', SECRET 'secret', ENDPOINT '127.0.0.1:{port}', USE_SSL false, \
             URL_STYLE 'path'); SET enable_http_metadata_cache = true"
        ))
        .unwrap();
    let query = "SELECT sum(i) FROM 'gs://bucket/g.csv'";
    assert_eq!(text(&mut connection, query), "3");
    // overwritten with the same size and ETag: the generation tells, in place of the ETag (HMAC-signed requests do
    // not ask for it, so the answer is checked)
    server.put("bucket/g.csv", b"i\n5\n6\n".to_vec());
    assert_eq!(
        error(&mut connection, query),
        "HTTP Error: GCS generation on reading file \"gs://bucket/g.csv\" was initially 1 and now it returned 2"
    );
    // the error dropped the cache's entry
    assert_eq!(text(&mut connection, query), "11");
    // with a bearer token, reads ask for the generation, and GCS refuses another
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET g (TYPE gcs, BEARER_TOKEN 'token', ENDPOINT '127.0.0.1:{port}', \
             USE_SSL false, URL_STYLE 'path')"
        ))
        .unwrap();
    assert_eq!(text(&mut connection, query), "11");
    server.put("bucket/g.csv", b"i\n7\n8\n".to_vec());
    assert_eq!(
        error(&mut connection, query),
        "HTTP Error: Object version on reading file \"gs://bucket/g.csv\" changed after it was opened: the server \
         rejected 2"
    );
    let asked = server.behaviour.requests.lock().unwrap().iter().any(|(_, headers)| {
        headers
            .iter()
            .any(|(name, value)| name == "x-goog-if-generation-match" && value == "2")
    });
    assert!(asked);
}

#[test]
fn url_parameters_override_secrets_and_choose_versions() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/p.csv", b"i\n1\n2\n".to_vec());
    server.put("bucket/p.csv", b"i\n5\n6\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the secret's key is wrong: only the URL's signs
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'wrong', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    let read = |query: &str| format!("SELECT sum(i) FROM read_csv('s3://bucket/{query}')");
    // off by default: the query is part of the key, and the error says how to turn them on
    let message = error(&mut connection, &read("p.csv?s3_secret_access_key=secret"));
    assert!(
        message.contains("'s3://bucket/p.csv?s3_secret_access_key=secret'")
            && message.contains("S3 URL parameters are disabled by default"),
        "{message}"
    );
    connection
        .query("SET s3_enable_deprecated_url_parameters = true")
        .unwrap();
    assert_eq!(text(&mut connection, &read("p.csv?s3_secret_access_key=secret")), "11");
    // a version chosen in the URL: its HEAD and its GETs ask for it
    assert_eq!(
        text(
            &mut connection,
            &read("p.csv?s3_secret_access_key=secret&s3_version_id=v1")
        ),
        "3"
    );
    // a glob passes the parameters on to what it finds
    assert_eq!(text(&mut connection, &read("p*.csv?s3_secret_access_key=secret")), "11");
    let message = error(&mut connection, &read("p*.csv?s3_version_id=v1"));
    assert!(
        message.contains("The s3_version_id parameter cannot be used with glob patterns"),
        "{message}"
    );
    let message = error(
        &mut connection,
        "COPY (SELECT 1 AS i) TO 's3://bucket/w.csv?s3_secret_access_key=secret&s3_version_id=v1'",
    );
    assert!(
        message.contains("s3_version_id is only supported for reading"),
        "{message}"
    );
    let message = error(&mut connection, &read("p.csv?s3_bogus=1"));
    assert!(message.contains("Invalid query parameters found"), "{message}");
    // errors show the URL without its parameters
    let message = error(&mut connection, &read("none.csv?s3_secret_access_key=secret"));
    assert!(message.contains("'s3://bucket/none.csv'"), "{message}");
    // false is for good: neither true nor RESET undo it, false again is fine
    connection
        .query("SET s3_enable_deprecated_url_parameters = false")
        .unwrap();
    for sql in [
        "SET s3_enable_deprecated_url_parameters = true",
        "RESET s3_enable_deprecated_url_parameters",
    ] {
        assert_eq!(
            error(&mut connection, sql),
            "Invalid Input Error: s3_enable_deprecated_url_parameters cannot be changed after being explicitly \
             disabled"
        );
    }
    connection
        .query("SET s3_enable_deprecated_url_parameters = false")
        .unwrap();
    let message = error(&mut connection, &read("p.csv?s3_secret_access_key=secret"));
    assert!(
        message.contains("S3 URL parameters are disabled by default"),
        "{message}"
    );
}

/// SSE-C: an S3 secret's `SSE_C_KEY` (or a URL's `s3_sse_c_key`) is sent, signed, with every request of an object's
/// contents and with no listing or delete, is never shown or logged, and is checked before any request.
/// A request the test server saw: its method, path and query, and headers.
type Request = (String, String, Vec<(String, String)>);

#[test]
fn sse_c_keys_go_with_object_requests_only() {
    const KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
    const KEY_MD5: &str = "hRasmdxgYDKV3nvbahU1MA==";
    const URL_KEY_MD5: &str = "stVppzwFuOlcRX0E+I8krg==";
    const URL_KEY_ENCODED: &str = "NGC%2BMSAeaf7aoO7ouZl%2FXHwpmf2v5ZMlPNZUr0361xQ%3D";
    let server = TestServer::start_tls();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    server.put("bucket/t.csv", b"i\n4\n5\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let secret = |extra: &str| {
        format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', URL_STYLE 'path', VERIFY_SSL false{extra})",
            server.port
        )
    };
    connection.query(&secret(&format!(", SSE_C_KEY '{KEY}'"))).unwrap();
    // shown redacted, and taken by S3 secrets only
    let shown = text(
        &mut connection,
        "SELECT secret_string FROM pintaildb_secrets() WHERE name = 's'",
    );
    assert!(shown.contains("sse_c_key=redacted") && !shown.contains(KEY), "{shown}");
    for secret_type in ["aws", "r2", "gcs"] {
        let message = error(
            &mut connection,
            &format!("CREATE SECRET bad (TYPE {secret_type}, SSE_C_KEY '{KEY}')"),
        );
        assert!(message.to_lowercase().contains("sse_c_key"), "{message}");
    }
    assert_eq!(
        error(&mut connection, &secret(", SSE_C_KEY 'not-a-key'")),
        "Invalid Input Error: SSE_C_KEY must be a valid base64-encoded 256-bit key"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) FROM pintaildb_settings() WHERE name = 's3_sse_c_key'"
        ),
        "0"
    );

    // reads, a PUT, a multipart upload, a glob and an overwrite, logged without redaction
    connection
        .query("CALL enable_logging('HTTP'); SET redact_http_logs = false; SET enable_http_metadata_cache = false")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/t.csv'"), "9");
    connection
        .query("COPY (SELECT range AS i FROM range(1000)) TO 's3://bucket/out/small.csv'")
        .unwrap();
    connection
        .query("COPY (SELECT range AS i, 'row number ' || range AS s FROM range(400000)) TO 's3://bucket/out/big.csv'")
        .unwrap();
    assert_eq!(server.behaviour.completed_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(
        text(&mut connection, "SELECT count(*) FROM glob('s3://bucket/out/*')"),
        "2"
    );
    let partitioned = "COPY (SELECT range % 2 AS k, range AS v FROM range(10)) TO 's3://bucket/parts' \
                       (FORMAT csv, PARTITION_BY (k), OVERWRITE)";
    connection.query(partitioned).unwrap();
    connection.query(partitioned).unwrap();

    // which requests carried the key: what each was, from its method and target
    let take = || {
        let requests = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
        let targets = std::mem::take(&mut *server.behaviour.targets.lock().unwrap());
        requests
            .into_iter()
            .zip(targets)
            .map(|((method, headers), target)| (method, target, headers))
            .collect::<Vec<_>>()
    };
    let value = |headers: &[(String, String)], name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let check = |requests: &[Request], md5: Option<&str>| {
        let mut kinds = std::collections::BTreeSet::new();
        for (method, target, headers) in requests {
            let kind = match method.as_str() {
                "GET" if target.contains("list-type=2") => "list",
                "POST" if target.contains("?delete") => "bulk delete",
                "DELETE" => "delete",
                "POST" if target.contains("uploads") => "start upload",
                "POST" => "complete upload",
                "PUT" if target.contains("partNumber=") => "part",
                "PUT" => "put",
                "HEAD" => "head",
                _ => "get",
            };
            kinds.insert(kind);
            let carries = if matches!(kind, "list" | "bulk delete" | "delete") {
                None
            } else {
                md5
            };
            assert_eq!(
                value(headers, "x-amz-server-side-encryption-customer-key-md5").as_deref(),
                carries,
                "{method} {target}"
            );
            let signed = value(headers, "authorization").unwrap_or_default();
            assert_eq!(
                (
                    value(headers, "x-amz-server-side-encryption-customer-algorithm").as_deref(),
                    signed.contains("x-amz-server-side-encryption-customer-key-md5"),
                ),
                (carries.map(|_| "AES256"), carries.is_some()),
                "{method} {target}"
            );
        }
        kinds
    };
    let kinds = check(&take(), Some(KEY_MD5));
    for kind in ["head", "get", "put", "start upload", "part", "complete upload", "list"] {
        assert!(kinds.contains(kind), "{kind}: {kinds:?}");
    }
    assert!(kinds.contains("delete") || kinds.contains("bulk delete"), "{kinds:?}");
    // the key is not in the log, even unredacted
    assert_eq!(
        text(
            &mut connection,
            &format!("SELECT count(*) FROM pintaildb_logs WHERE contains(message, '{KEY}')")
        ),
        "0"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT count(*) > 0 FROM pintaildb_logs_parsed('HTTP') \
             WHERE request.headers['x-amz-server-side-encryption-customer-key'] = 'redacted'"
        ),
        "true"
    );

    // C++'s checks, before any request
    let query = "SELECT sum(i) FROM 's3://bucket/t.csv'";
    for (extra, expected) in [
        (
            format!(", SSE_C_KEY '{KEY}', KMS_KEY_ID 'kms'"),
            "SSE_C_KEY and KMS_KEY_ID cannot be configured together",
        ),
        (
            format!(", SSE_C_KEY '{KEY}', USE_SSL false"),
            "SSE_C_KEY requires an HTTPS endpoint",
        ),
    ] {
        connection.query(&secret(&extra)).unwrap();
        let message = error(&mut connection, query);
        assert!(message.contains(expected), "{message}");
    }
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID '', SECRET '', REGION 'eu-west-1', \
             ENDPOINT 'https://127.0.0.1:{}', URL_STYLE 'path', VERIFY_SSL false, SSE_C_KEY '{KEY}')",
            server.port
        ))
        .unwrap();
    let message = error(&mut connection, query);
    assert!(
        message.contains("SSE_C_KEY requires both KEY_ID and SECRET"),
        "{message}"
    );
    assert!(take().is_empty());

    // the URL's key, with URL parameters: over a secret without one, over a secret's, and an empty one for none
    connection
        .query("SET s3_enable_deprecated_url_parameters = true")
        .unwrap();
    connection.query(&secret("")).unwrap();
    let read = |query: &str| format!("SELECT sum(i) FROM read_csv('s3://bucket/t.csv?{query}')");
    assert_eq!(
        text(&mut connection, &read(&format!("s3_sse_c_key={URL_KEY_ENCODED}"))),
        "9"
    );
    check(&take(), Some(URL_KEY_MD5));
    connection.query(&secret(&format!(", SSE_C_KEY '{KEY}'"))).unwrap();
    assert_eq!(
        text(&mut connection, &read(&format!("s3_sse_c_key={URL_KEY_ENCODED}"))),
        "9"
    );
    check(&take(), Some(URL_KEY_MD5));
    assert_eq!(text(&mut connection, &read("s3_sse_c_key=")), "9");
    check(&take(), None);
    let message = error(&mut connection, &read("s3_sse_c_key=not-a-key"));
    assert!(message.contains("s3_sse_c_key"), "{message}");
    assert!(take().is_empty());
}

/// `s3_url_scheme_aliases` (the C++ baseline's `test/sql/secrets/s3_url_scheme_aliases.test` and
/// `scheme_alias_isolation_test.cpp`): schemes served as plain S3, which need a secret scoped to them and an endpoint.
#[test]
fn url_scheme_aliases_are_served_as_s3() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "oss_key".into(),
        secret: "oss_secret".into(),
        region: "us-east-1".into(),
    });
    server.put("bucket/p1.csv", b"i\n1\n2\n".to_vec());
    server.put("bucket/p2.csv", b"i\n10\n".to_vec());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let not_found = |message: &str| message.contains("No files found") || message.contains("No such file");
    // without the setting, no file system takes oss://
    let message = error(&mut connection, "FROM 'oss://bucket/p1.csv'");
    assert!(not_found(&message), "{message}");
    connection.query("SET s3_url_scheme_aliases = ['oss']").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT current_setting('s3_url_scheme_aliases')"),
        "[oss]"
    );
    // the default scope of an S3 secret has no alias in it
    connection
        .query("CREATE SECRET default_scope (TYPE s3, KEY_ID 'k', SECRET 's')")
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT scope FROM pintaildb_secrets() WHERE name = 'default_scope'"
        ),
        "['s3://', 's3n://', 's3a://']"
    );
    connection
        .query(&format!(
            "CREATE SECRET oss (TYPE s3, KEY_ID 'oss_key', SECRET 'oss_secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path', SCOPE 'oss://')",
            server.port
        ))
        .unwrap();
    connection
        .query("CREATE SECRET cos (TYPE s3, KEY_ID 'cos_key', SECRET 'cos_secret', SCOPE 'cos://')")
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT name FROM which_secret('oss://bucket/p1.csv', 's3')"
        ),
        "oss"
    );
    // reads, globs (whose files keep the alias) and writes go to the endpoint, signed with the alias's secret
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 'oss://bucket/p1.csv'"), "3");
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 'oss://bucket/p*.csv'"), "13");
    assert_eq!(
        text(
            &mut connection,
            "SELECT string_agg(file, ',' ORDER BY file) FROM glob('oss://bucket/*.csv')"
        ),
        "oss://bucket/p1.csv,oss://bucket/p2.csv"
    );
    connection
        .query("COPY (SELECT 7 AS i) TO 'oss://bucket/w.csv'")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 'oss://bucket/w.csv'"), "7");
    // a bucket-less URL is S3's error now, not the local file system's
    let message = error(&mut connection, "FROM 'oss:///p1.csv'");
    assert!(message.contains("URL needs to contain a bucket name"), "{message}");
    // lower case, trimmed, once each
    connection
        .query("SET s3_url_scheme_aliases = ['OSS', 'oss', ' cos ']")
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT current_setting('s3_url_scheme_aliases')"),
        "[oss, cos]"
    );
    for (aliases, expected) in [
        (
            "['oss://']",
            "Invalid URL scheme alias 'oss://': provide bare scheme names such as 'oss'",
        ),
        ("['oss bucket']", "provide bare scheme names"),
        ("['']", "provide bare scheme names"),
        ("['oss', NULL]", "s3_url_scheme_aliases does not accept NULL elements"),
        (
            "['s3']",
            "Scheme 's3' is already handled by a built-in filesystem and cannot be added to 's3_url_scheme_aliases'",
        ),
        ("['https']", "already handled by a built-in filesystem"),
        ("['file']", "already handled by a built-in filesystem"),
        ("['az']", "already handled by a built-in filesystem"),
        ("['abfss']", "already handled by a built-in filesystem"),
        ("['ABFS']", "Scheme 'abfs' is already handled"),
        ("['hf']", "already handled by a built-in filesystem"),
    ] {
        let message = error(&mut connection, &format!("SET s3_url_scheme_aliases = {aliases}"));
        assert!(message.contains(expected), "{aliases}: {message}");
    }
    // a refused value leaves the setting as it was
    assert_eq!(
        text(&mut connection, "SELECT current_setting('s3_url_scheme_aliases')"),
        "[oss, cos]"
    );
    for statement in [
        "SET SESSION s3_url_scheme_aliases = ['oss']",
        "RESET SESSION s3_url_scheme_aliases",
    ] {
        let message = error(&mut connection, statement);
        assert!(
            message.contains("s3_url_scheme_aliases can only be set globally"),
            "{statement}: {message}"
        );
    }
    // the setting is the database's: another connection routes by it, another database does not
    let mut other = database.connect().unwrap();
    assert_eq!(
        text(&mut other, "SELECT current_setting('s3_url_scheme_aliases')"),
        "[oss, cos]"
    );
    let elsewhere = Database::open_in_memory().unwrap();
    let mut elsewhere = elsewhere.connect().unwrap();
    let message = error(&mut elsewhere, "FROM 'oss://bucket/p1.csv'");
    assert!(not_found(&message), "{message}");
    // an alias is not AWS: no endpoint is an error, not s3.amazonaws.com, and a URL parameter cannot clear it
    let message = error(&mut connection, "FROM 'cos://bucket/p1.csv'");
    assert!(
        message.contains("An aliased URL scheme requires an endpoint; provide ENDPOINT in the secret, set s3_endpoint"),
        "{message}"
    );
    connection
        .query("SET s3_enable_deprecated_url_parameters = true")
        .unwrap();
    connection.query("SET s3_endpoint = 'storage.example.com'").unwrap();
    for query in ["?s3_endpoint=", "?s3_endpoint=%20"] {
        let message = error(&mut connection, &format!("FROM 'cos://bucket/p1.csv{query}'"));
        assert!(
            message.contains("An aliased URL scheme requires an endpoint"),
            "{query}: {message}"
        );
    }
    // RESET and an empty list both stop the routing
    connection.query("RESET s3_url_scheme_aliases").unwrap();
    assert_eq!(
        text(&mut connection, "SELECT current_setting('s3_url_scheme_aliases')"),
        "[]"
    );
    let message = error(&mut connection, "FROM 'oss://bucket/p1.csv'");
    assert!(not_found(&message), "{message}");
    connection.query("SET s3_url_scheme_aliases = ['oss']").unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 'oss://bucket/p1.csv'"), "3");
    connection.query("SET s3_url_scheme_aliases = []").unwrap();
    let message = error(&mut connection, "FROM 'oss://bucket/p1.csv'");
    assert!(not_found(&message), "{message}");
}

/// `S3GlobResult`'s strategy: a glob whose first page is dense in its directories lists by directory (`delimiter=/`),
/// only those the pattern can match and several at once; `s3_list_concurrency` and `s3_allow_recursive_globbing`
/// keep it flat; a throttled directory is listed once more, alone.
/// `glob(...)` finds its files as it runs (`LazyMultiFileList`): a query that needs the first files lists only the
/// pages that hold them.
#[test]
fn a_glob_lists_only_the_pages_a_query_needs() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    for file in 0..500 {
        server.put(&format!("bucket/many/f{file:03}.csv"), b"i\n1\n".to_vec());
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false",
            server.port
        ))
        .unwrap();
    let mut files = |query: &str| {
        b.lists.store(0, Ordering::SeqCst);
        let result = connection.query(query).unwrap();
        let found: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        (found, b.lists.load(Ordering::SeqCst))
    };
    let all: Vec<String> = (0..500)
        .map(|file| format!("s3://bucket/many/f{file:03}.csv"))
        .collect();
    assert_eq!(
        files("SELECT file FROM glob('s3://bucket/many/*.csv')"),
        (all.clone(), 5)
    );
    assert_eq!(
        files("SELECT file FROM glob('s3://bucket/many/*.csv') LIMIT 3"),
        (all[..3].to_vec(), 1)
    );
    // the files of the second page need the first two
    assert_eq!(
        files("SELECT file FROM glob('s3://bucket/many/*.csv') LIMIT 2 OFFSET 150"),
        (all[150..152].to_vec(), 2)
    );
    // a pattern that matches nothing on the first pages lists until it finds a file (`f` is the listing's prefix,
    // what the wildcard matches is not)
    assert_eq!(
        files("SELECT file FROM glob('s3://bucket/many/f[4]*.csv') LIMIT 1"),
        (all[400..401].to_vec(), 5)
    );
    // several patterns, in turn; a later one is not listed while an earlier one gives enough
    assert_eq!(
        files("SELECT file FROM glob(['s3://bucket/many/f[0]*.csv', 's3://bucket/many/f[1]*.csv']) LIMIT 1"),
        (all[..1].to_vec(), 1)
    );
    assert_eq!(
        files("SELECT count(*)::VARCHAR FROM glob(['s3://bucket/many/f[0]*.csv', 's3://bucket/many/f[1]*.csv'])"),
        (vec!["200".to_string()], 10)
    );
    // EXPLAIN binds the call without listing
    b.lists.store(0, Ordering::SeqCst);
    let result = connection
        .query("EXPLAIN SELECT file FROM glob('s3://bucket/many/*.csv')")
        .unwrap();
    let plan = result.value(1, 0).try_to_string().unwrap();
    assert!(
        plan.contains("Glob") && plan.contains("Function: GLOB") && plan.contains("~1 row"),
        "{plan}"
    );
    assert_eq!(b.lists.load(Ordering::SeqCst), 0);
}

/// `read_parquet` of a glob binds on its first file and reads the rest as the scan comes to them
/// (`GlobMultiFileList`): a query that stops early lists only the pages it needs, beyond the 500 files the
/// cardinality estimate counts (`GetFileCount(500)`), and opens only the files it reads.
#[test]
fn read_parquet_lists_and_opens_only_the_files_a_query_needs() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    let dir = std::env::temp_dir().join(format!("pintail-lazy-parquet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i FROM range(10)) TO '{}'",
            local.display()
        ))
        .unwrap();
    let data = std::fs::read(&local).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    for file in 0..1200 {
        server.put(&format!("bucket/flat/f{file:04}.parquet"), data.clone());
    }
    for file in 0..300 {
        server.put(&format!("bucket/hive/k={}/f{file:04}.parquet", file % 3), data.clone());
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false",
            server.port
        ))
        .unwrap();
    let mut run = |query: &str| {
        b.lists.store(0, Ordering::SeqCst);
        b.targets.lock().unwrap().clear();
        let result = connection.query(query).unwrap();
        let rows: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        let opened: std::collections::BTreeSet<String> = b
            .targets
            .lock()
            .unwrap()
            .iter()
            .filter(|target| !target.contains("list-type=2"))
            .map(|target| target.split('?').next().unwrap().to_string())
            .collect();
        (rows, b.lists.load(Ordering::SeqCst), opened.len())
    };
    let flat = "read_parquet('s3://bucket/flat/*.parquet')";
    // the whole glob is listed and every file read
    let (rows, lists, opened) = run(&format!("SELECT count(*)::VARCHAR FROM {flat}"));
    assert_eq!((rows, lists, opened), (vec!["12000".to_string()], 12, 1200));
    // the first rows: the first page, and no more files than it found (the read-ahead opens those it may ahead of
    // the scan, of the files found: `FETCH_IF_AVAILABLE`)
    let (rows, lists, opened) = run(&format!("SELECT i::VARCHAR FROM {flat} LIMIT 3"));
    assert_eq!(
        (rows, lists),
        (vec!["0".to_string(), "1".to_string(), "2".to_string()], 1)
    );
    assert!(opened <= 100, "{opened} files opened");
    // hive partitions are detected from every file, as C++ does when the first has them
    let (rows, lists, _) = run("SELECT k::VARCHAR FROM read_parquet('s3://bucket/hive/*/*.parquet') LIMIT 1");
    assert_eq!((rows, lists), (vec!["0".to_string()], 3));
    // and union_by_name reads the schema of every file
    let (rows, lists, _) =
        run("SELECT i::VARCHAR FROM read_parquet('s3://bucket/flat/*.parquet', union_by_name = true) LIMIT 1");
    assert_eq!((rows, lists), (vec!["0".to_string()], 12));
    // a pattern that finds nothing is the bind's error; a later one, the scan's
    let message = connection
        .query("SELECT * FROM read_parquet('s3://bucket/none/*.parquet')")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("No files found that match the pattern \"s3://bucket/none/*.parquet\""),
        "{message}"
    );
    let message = connection
        .query("SELECT count(*) FROM read_parquet(['s3://bucket/flat/f000*.parquet', 's3://bucket/none/*.parquet'])")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("No files found that match the pattern \"s3://bucket/none/*.parquet\""),
        "{message}"
    );
}

#[test]
fn a_scan_on_threads_reads_files_while_the_glob_is_listed() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    let dir = std::env::temp_dir().join(format!("pintail-lazy-parallel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    // files of two row groups each, and their numbers 0..1200 times 10 to 1200 times 10 plus 9
    let mut files = Vec::new();
    for file in 0..4 {
        let local = dir.join(format!("t{file}.parquet"));
        connection
            .query(&format!(
                "COPY (SELECT range AS i FROM range(0, 10)) TO '{}' (ROW_GROUP_SIZE 5)",
                local.display()
            ))
            .unwrap();
        files.push(std::fs::read(&local).unwrap());
    }
    let _ = std::fs::remove_dir_all(&dir);
    for file in 0..1200 {
        server.put(&format!("bucket/flat/f{file:04}.parquet"), files[file % 4].clone());
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false; SET threads = 4",
            server.port
        ))
        .unwrap();
    let flat = "read_parquet('s3://bucket/flat/*.parquet')";
    for read_ahead in ["-1", "0"] {
        connection
            .query(&format!("SET read_ahead_depth = {read_ahead}"))
            .unwrap();
        b.targets.lock().unwrap().clear();
        let result = connection
            .query(&format!(
                "SELECT count(*)::VARCHAR || ' ' || sum(i)::VARCHAR FROM {flat}"
            ))
            .unwrap();
        assert_eq!(
            result.value(0, 0).try_to_string().unwrap(),
            "12000 54000",
            "read_ahead_depth {read_ahead}"
        );
        // every page is listed, and files are read before the last page is (the bind reads the first, the estimate lists
        // five pages), where the scan listed and opened every file before its first row
        let targets = b.targets.lock().unwrap().clone();
        let last_list = targets.iter().rposition(|t| t.contains("list-type=2")).unwrap();
        let lists = targets.iter().filter(|t| t.contains("list-type=2")).count();
        assert_eq!(lists, 12, "read_ahead_depth {read_ahead}");
        let first_read = targets.iter().position(|t| t.contains("/f0200.parquet")).unwrap();
        assert!(
            first_read < last_list,
            "read_ahead_depth {read_ahead}: {first_read} >= {last_list}"
        );
    }
    // so do the scans of CSV files, a file each, and of JSON files, in parts
    for file in 0..1200 {
        server.put(
            &format!("bucket/csv/f{file:04}.csv"),
            format!("i\n{file}\n").into_bytes(),
        );
        server.put(
            &format!("bucket/json/f{file:04}.json"),
            format!("{{\"i\": {file}}}\n").into_bytes(),
        );
    }
    for (scan, name) in [
        ("read_csv('s3://bucket/csv/*.csv')", "/f0200.csv"),
        ("read_json('s3://bucket/json/*.json')", "/f0200.json"),
    ] {
        b.targets.lock().unwrap().clear();
        let result = connection
            .query(&format!(
                "SELECT count(*)::VARCHAR || ' ' || sum(i)::VARCHAR FROM {scan}"
            ))
            .unwrap();
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), "1200 719400", "{scan}");
        let targets = b.targets.lock().unwrap().clone();
        let last_list = targets.iter().rposition(|t| t.contains("list-type=2")).unwrap();
        let lists = targets.iter().filter(|t| t.contains("list-type=2")).count();
        assert_eq!(lists, 12, "{scan}");
        let first_read = targets.iter().position(|t| t.contains(name)).unwrap();
        assert!(first_read < last_list, "{scan}: {first_read} >= {last_list}");
    }
    // a later pattern that finds nothing is the scan's error, on threads too
    for scan in ["read_csv", "read_json"] {
        let extension = &scan[5..];
        let message = connection
            .query(&format!(
                "SELECT count(*) FROM {scan}(['s3://bucket/{extension}/f000*.{extension}', \
                 's3://bucket/none/*.{extension}'])"
            ))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!(
                "No files found that match the pattern \"s3://bucket/none/*.{extension}\""
            )),
            "{message}"
        );
    }
    let message = connection
        .query("SELECT count(*) FROM read_parquet(['s3://bucket/flat/f000*.parquet', 's3://bucket/none/*.parquet'])")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("No files found that match the pattern \"s3://bucket/none/*.parquet\""),
        "{message}"
    );
}

#[test]
fn read_csv_and_read_json_list_and_open_only_the_files_a_query_needs() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    for file in 0..1200 {
        server.put(
            &format!("bucket/csv/f{file:04}.csv"),
            format!("i\n{file}\n").into_bytes(),
        );
        server.put(
            &format!("bucket/json/f{file:04}.json"),
            format!("{{\"i\": {file}}}\n").into_bytes(),
        );
    }
    for file in 0..300 {
        server.put(
            &format!("bucket/hive/k={}/f{file:04}.csv", file % 3),
            format!("i\n{file}\n").into_bytes(),
        );
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the test server keeps a file's ETag when it changes, and the test counts requests: no external file cache
    connection.query("SET enable_external_file_cache = false").unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false",
            server.port
        ))
        .unwrap();
    let mut run = |query: &str| {
        b.lists.store(0, Ordering::SeqCst);
        b.targets.lock().unwrap().clear();
        let result = connection.query(query).unwrap();
        let rows: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        let opened: std::collections::BTreeSet<String> = b
            .targets
            .lock()
            .unwrap()
            .iter()
            .filter(|target| !target.contains("list-type=2"))
            .map(|target| target.split('?').next().unwrap().to_string())
            .collect();
        (rows, b.lists.load(Ordering::SeqCst), opened.len())
    };
    let first_three = vec!["0".to_string(), "1".to_string(), "2".to_string()];
    for scan in [
        "read_csv('s3://bucket/csv/*.csv')",
        "read_json('s3://bucket/json/*.json')",
    ] {
        // the whole glob is listed and every file read
        let (rows, lists, opened) = run(&format!(
            "SELECT count(*)::VARCHAR || ' ' || sum(i)::VARCHAR FROM {scan}"
        ));
        assert_eq!(
            (rows, lists, opened),
            (vec!["1200 719400".to_string()], 12, 1200),
            "{scan}"
        );
        // the first rows: the first page, of which the files the bind samples for the schema (10 for CSV, 32 for
        // JSON) and those the scan reads
        let (rows, lists, opened) = run(&format!("SELECT i::VARCHAR FROM {scan} LIMIT 3"));
        assert_eq!((&rows, lists), (&first_three, 1), "{scan}");
        assert!(opened <= 32, "{scan}: {opened} files opened");
    }
    // hive partitions are detected from every file, as C++ does when the first has them
    let (rows, lists, _) = run("SELECT k::VARCHAR FROM read_csv('s3://bucket/hive/*/*.csv') LIMIT 1");
    assert_eq!((rows, lists), (vec!["0".to_string()], 3));
    // union_by_name sniffs every file
    let (rows, lists, opened) =
        run("SELECT i::VARCHAR FROM read_csv('s3://bucket/csv/*.csv', union_by_name = true) LIMIT 1");
    assert_eq!((rows, lists, opened), (vec!["0".to_string()], 12, 1200));
    // a pattern that finds nothing is the bind's error; a later one, the scan's
    for (function, extension) in [("read_csv", "csv"), ("read_json", "json")] {
        let message = connection
            .query(&format!("SELECT * FROM {function}('s3://bucket/none/*.{extension}')"))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!(
                "No files found that match the pattern \"s3://bucket/none/*.{extension}\""
            )),
            "{message}"
        );
        let message = connection
            .query(&format!(
                "SELECT count(*) FROM {function}(['s3://bucket/{extension}/f000*.{extension}', \
                 's3://bucket/none/*.{extension}'])"
            ))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!(
                "No files found that match the pattern \"s3://bucket/none/*.{extension}\""
            )),
            "{message}"
        );
    }
}

#[test]
fn globs_list_by_directory_when_directories_are_dense() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    for directory in ["y=1", "y=2", "y=3"] {
        for file in 0..60 {
            server.put(&format!("bucket/data/{directory}/f{file:02}.csv"), b"i\n1\n".to_vec());
        }
    }
    for file in 0..10 {
        server.put(&format!("bucket/data/z/f{file}.csv"), b"i\n100\n".to_vec());
    }
    let b = &server.behaviour;
    b.list_page_size.store(50, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    let files = "glob('s3://bucket/data/y=*/*.csv')";
    let expected: Vec<String> = (1..=3)
        .flat_map(|y| (0..60).map(move |f| format!("s3://bucket/data/y={y}/f{f:02}.csv")))
        .collect();
    let glob = |connection: &mut pintaildb::Connection| {
        b.targets.lock().unwrap().clear();
        b.most_lists_in_flight.store(0, Ordering::SeqCst);
        let result = connection.query(&format!("SELECT file FROM {files}")).unwrap();
        let found: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        assert_eq!(found, expected);
        let lists: Vec<String> = b
            .targets
            .lock()
            .unwrap()
            .iter()
            .filter(|target| target.contains("list-type=2"))
            .cloned()
            .collect();
        lists
    };
    // 50 keys of one directory on a first page of more: dense if 20 listings or more go at once, which the default
    // of four a core gives only from 5 cores on, so listed again by directory, and `data/z/` is not
    connection.query("SET async_threads = 32").unwrap();
    b.list_delay_ms.store(250, Ordering::SeqCst);
    let lists = glob(&mut connection);
    assert!(lists.iter().any(|target| target.contains("delimiter=%2F")), "{lists:?}");
    for directory in ["y%3D1", "y%3D2", "y%3D3"] {
        assert!(
            lists
                .iter()
                .any(|target| target.contains(&format!("prefix=data%2F{directory}%2F"))),
            "{directory}: {lists:?}"
        );
    }
    assert!(
        !lists.iter().any(|target| target.contains("prefix=data%2Fz%2F")),
        "{lists:?}"
    );
    assert!(b.most_lists_in_flight.load(Ordering::SeqCst) > 1);
    b.list_delay_ms.store(0, Ordering::SeqCst);
    // and the rows are those of the files found
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/data/y=*/*.csv'"),
        "180"
    );
    // too few listings at once for a directory of 50 keys to pay: flat
    connection.query("SET s3_list_concurrency = 4").unwrap();
    let lists = glob(&mut connection);
    assert!(!lists.iter().any(|target| target.contains("delimiter")), "{lists:?}");
    connection.query("RESET s3_list_concurrency").unwrap();
    connection.query("SET s3_allow_recursive_globbing = false").unwrap();
    let lists = glob(&mut connection);
    assert!(!lists.iter().any(|target| target.contains("delimiter")), "{lists:?}");
    connection.query("RESET s3_allow_recursive_globbing").unwrap();
    for value in ["0", "NULL"] {
        let message = error(&mut connection, &format!("SET s3_list_concurrency = {value}"));
        assert!(message.contains("s3_list_concurrency must be at least 1"), "{message}");
    }
    // a directory S3 throttles past its retries is listed once more, alone, with C++'s warning that fewer
    // directories are listed at once; twice is the glob's error
    connection
        .query("SET http_retries = 0; SET enable_logging = true")
        .unwrap();
    *b.throttle_prefix.lock().unwrap() = Some(("data/y=2/".into(), 1));
    glob(&mut connection);
    let warning = text(
        &mut connection,
        "SELECT string_agg(message, '|') FROM pintaildb_logs() WHERE log_level = 'WARNING'",
    );
    assert!(
        warning.starts_with(
            "S3 throttled listing requests for glob \"s3://bucket/data/y=*/*.csv\" - reducing concurrent list \
             requests from "
        ),
        "{warning}"
    );
    *b.throttle_prefix.lock().unwrap() = Some(("data/y=2/".into(), 2));
    let message = error(&mut connection, &format!("SELECT file FROM {files}"));
    assert!(message.contains("SlowDown") || message.contains("503"), "{message}");
}

/// A request S3 answers with the bucket's region (`GetRegionRedirect`) is sent again there, with C++'s warning for a
/// file's reads and a glob's listings; the files a glob found start in that region (`AppendMatchingFiles`'
/// `s3_region`), and so does a file the database's metadata cache knows S3 redirected (`InitializeFromCacheEntry`).
#[test]
fn globs_and_reads_pass_on_the_region_s3_names() {
    let server = TestServer::start();
    for file in 0..5 {
        server.put(&format!("bucket/dir/f{file}.csv"), format!("i\n{file}\n").into_bytes());
    }
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let wrong_region = || server.behaviour.wrong_region_answers.swap(0, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); SET enable_logging = true",
            server.port
        ))
        .unwrap();
    let warnings = |connection: &mut pintaildb::Connection| {
        let result = connection
            .query("SELECT message FROM pintaildb_logs() WHERE log_level = 'WARNING' ORDER BY timestamp")
            .unwrap();
        let messages: Vec<String> = (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect();
        connection.query("CALL truncate_pintaildb_logs()").unwrap();
        messages
    };
    let advice = "Consider setting the S3 region to this explicitly to avoid extra round-trips.";

    // the glob's first listing goes to the secret's region and is sent again in the bucket's; the files it found are
    // read in that region at once
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM read_csv('s3://bucket/dir/*.csv')"),
        "10"
    );
    assert_eq!(wrong_region(), 1);
    assert_eq!(
        warnings(&mut connection),
        [format!(
            "Ran S3 glob \"s3://bucket/dir/\" from incorrect region \"us-east-1\" - retrying with updated region \
             \"eu-west-1\".\n{advice}"
        )]
    );

    // a file read alone: its HEAD goes to the secret's region, once, and the reads after it do not
    assert_eq!(text(&mut connection, "SELECT i FROM 's3://bucket/dir/f3.csv'"), "3");
    assert_eq!(wrong_region(), 1);
    assert_eq!(
        warnings(&mut connection),
        [format!(
            "Read S3 file \"s3://bucket/dir/f3.csv\" from incorrect region \"us-east-1\" - retrying with updated \
             region \"eu-west-1\".\n{advice}"
        )]
    );

    // the database's metadata cache keeps the region of what it knows: a later query starts in it
    connection.query("SET enable_http_metadata_cache = true").unwrap();
    assert_eq!(text(&mut connection, "SELECT i FROM 's3://bucket/dir/f4.csv'"), "4");
    assert_eq!(wrong_region(), 1);
    assert_eq!(text(&mut connection, "SELECT i FROM 's3://bucket/dir/f4.csv'"), "4");
    assert_eq!(wrong_region(), 0);
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/dir/*.csv'"),
        "10"
    );
    assert_eq!(wrong_region(), 1);
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM 's3://bucket/dir/*.csv'"),
        "10"
    );
    // the listing is sent to the secret's region again (C++ keeps no region of a glob), the files are not
    assert_eq!(wrong_region(), 1);
    warnings(&mut connection);

    // with the bucket's region set, nothing is corrected and nothing is said
    connection.query("SET enable_http_metadata_cache = false").unwrap();
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    assert_eq!(
        text(&mut connection, "SELECT sum(i) FROM read_csv('s3://bucket/dir/*.csv')"),
        "10"
    );
    assert_eq!(wrong_region(), 0);
    assert!(warnings(&mut connection).is_empty());

    // a warning is an error where warnings are errors
    connection
        .query(&format!(
            "CREATE OR REPLACE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    connection.query("SET warnings_as_errors = true").unwrap();
    let message = error(&mut connection, "SELECT i FROM 's3://bucket/dir/f1.csv'");
    assert!(message.contains("Read S3 file"), "{message}");
}

/// A `config` secret's refresh (`S3SecretBuilder::SetRefresh` and `SetRefreshInfo`, `TryRefreshS3Secret`), after
/// C++'s `secret_refresh.test` and `secret_refresh_persistent.test`: when S3 refuses the secret's key, the secret is
/// made again from `REFRESH_INFO`, or from the options it was made with, and the request sent once more.
#[test]
fn config_secrets_refresh_when_s3_refuses_their_key() {
    let server = TestServer::start();
    server.put("bucket/a.csv", b"i\n1\n2\n".to_vec());
    server.put("bucket/b.csv", b"i\n3\n".to_vec());
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    let directory = std::env::temp_dir().join(format!("pintail-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let open = || {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "SET secret_directory = '{}'; SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; \
                 SET s3_url_style = 'path'; SET s3_region = 'us-east-1'; SET enable_logging = true; \
                 SET allow_unredacted_secrets = true",
                directory.display(),
                server.port
            ))
            .unwrap();
        (database, connection)
    };
    let (_database, mut connection) = open();
    let refreshed = "SELECT count(*) FROM pintaildb_logs() WHERE message LIKE '%Successfully refreshed secret%'";
    let create =
        |options: &str| format!("CREATE OR REPLACE SECRET s1 (TYPE s3, KEY_ID 'BOGUS', SECRET 'ALSO BOGUS'{options})");
    let refresh_info = ", REFRESH_INFO MAP {'KEY_ID': 'key', 'SECRET': 'secret'}";

    // wrong at first, right once refreshed: the read succeeds, the secret holds the new key, and the refresh is logged
    connection.query(&create(refresh_info)).unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"), "3");
    assert_eq!(
        text(
            &mut connection,
            "SELECT message[0:46] FROM pintaildb_logs() WHERE message LIKE '%Successfully refreshed secret%'"
        ),
        "Successfully refreshed secret: \"s1\", new key_i"
    );
    assert_eq!(
        text(
            &mut connection,
            "SELECT secret_string LIKE '%key_id=key;%' FROM pintaildb_secrets(redact=false) WHERE name = 's1'"
        ),
        "true"
    );
    connection.query("CALL truncate_pintaildb_logs()").unwrap();

    // REFRESH (any value) keeps the options it was made with, which S3 refuses again: its error, nothing logged
    connection.query(&create(", REFRESH 1")).unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT secret_string LIKE '%refresh=auto;refresh_info={''key_id'': BOGUS, ''secret'': ALSO BOGUS, \
             ''refresh'': 1}%' FROM pintaildb_secrets(redact=false) WHERE name = 's1'"
        ),
        "true"
    );
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(message.contains("403"), "{message}");
    assert_eq!(text(&mut connection, refreshed), "0");

    // REFRESH_INFO the provider refuses: the refresh's error
    connection
        .query(&create(", REFRESH_INFO MAP {'THIS_KEY_DOES_NOT_EXIST': 'BOGUS'}"))
        .unwrap();
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(
        message.contains(
            "Exception thrown while trying to refresh secret \"s1\". To fix this, please recreate or remove the \
             secret and try again. Error: 'Invalid Input Error: Unknown named parameter passed to \
             CreateSecretFunctionInternal: this_key_does_not_exist'"
        ),
        "{message}"
    );

    // not both; and a refresh_info with SSE_C_KEY in it is redacted
    let message = error(
        &mut connection,
        "CREATE SECRET conflict (TYPE S3, KEY_ID '123', SECRET 'secret', REFRESH AUTO, \
         REFRESH_INFO MAP {'KEY_ID': '456', 'SECRET': 'new_secret'})",
    );
    assert_eq!(
        message,
        "Invalid Input Error: Can not set `refresh` and `refresh_info` at the same time"
    );
    connection
        .query(
            "CREATE SECRET sse (TYPE S3, SCOPE 's3://elsewhere', REFRESH 'auto', \
             SSE_C_KEY 'MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=')",
        )
        .unwrap();
    assert_eq!(
        text(
            &mut connection,
            "SELECT secret_string LIKE '%refresh_info=redacted%' FROM pintaildb_secrets() WHERE name = 'sse'"
        ),
        "true"
    );

    // S3 answers 400 with an error code that says the token is stale: refreshed, for a read and for a glob's listing
    *server.behaviour.stale_key_code.lock().unwrap() = Some("ExpiredToken".into());
    connection.query(&create(refresh_info)).unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"), "3");
    *server.behaviour.stale_key_code.lock().unwrap() = Some("InvalidToken".into());
    connection.query(&create(refresh_info)).unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/*.csv'"), "6");
    // any other 400 is not
    *server.behaviour.stale_key_code.lock().unwrap() = Some("InvalidRequest".into());
    connection.query(&create(refresh_info)).unwrap();
    let message = error(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'");
    assert!(message.contains("400"), "{message}");
    *server.behaviour.stale_key_code.lock().unwrap() = None;

    // a persistent secret is refreshed where it is stored, and stays so
    connection.query("DROP SECRET s1").unwrap();
    connection
        .query("CREATE PERSISTENT SECRET p1 (TYPE s3, KEY_ID 'BOGUS', SECRET 'ALSO BOGUS', REFRESH_INFO MAP {'KEY_ID': 'key', 'SECRET': 'secret'})")
        .unwrap();
    assert_eq!(text(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"), "3");
    let stored = "SELECT name, persistent, storage, secret_string LIKE '%key_id=key;%' FROM pintaildb_secrets(redact=false) \
                  WHERE name = 'p1'";
    let row = |connection: &mut pintaildb::Connection| {
        let result = connection.query(stored).unwrap();
        assert_eq!(result.row_count(), 1);
        (0..4)
            .map(|column| result.value(column, 0).try_to_string().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(row(&mut connection), ["p1", "true", "local_file", "true"]);
    drop(connection);
    let (_database, mut connection) = open();
    assert_eq!(row(&mut connection), ["p1", "true", "local_file", "true"]);
    connection.query("DROP SECRET p1").unwrap();
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn remote_files_are_read_through_the_external_file_cache() {
    let dir = std::env::temp_dir().join(format!("pintail-remote-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(20000)) TO '{}' (ROW_GROUP_SIZE 5000)",
            local.display()
        ))
        .unwrap();
    let parquet = std::fs::read(&local).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let http = TestServer::start();
    http.put("t.parquet", parquet);
    http.put("t.csv", b"i,s\n1,a\n2,b\n3,c\n".to_vec());
    http.put("t.json", b"{\"i\": 1}\n{\"i\": 2}\n{\"i\": 5}\n".to_vec());
    let b = http.behaviour.clone();
    let gets = || b.gets.swap(0, Ordering::SeqCst);
    let queries = [
        (
            format!("SELECT sum(i)::VARCHAR FROM '{}'", http.url("t.parquet")),
            "199990000",
        ),
        (
            format!("SELECT sum(i)::VARCHAR FROM read_csv('{}')", http.url("t.csv")),
            "6",
        ),
        (
            format!("SELECT sum(i)::VARCHAR FROM read_json('{}')", http.url("t.json")),
            "8",
        ),
        (
            format!("SELECT size::VARCHAR FROM read_blob('{}')", http.url("t.csv")),
            "16",
        ),
    ];
    // the first reads of each file get it from the server; the same queries again read the cache
    for (query, expected) in &queries {
        assert_eq!(text(&mut connection, query), *expected, "{query}");
    }
    assert!(gets() > 0);
    for (query, expected) in &queries {
        assert_eq!(text(&mut connection, query), *expected, "{query}");
        assert_eq!(gets(), 0, "{query}");
    }
    let cached = text(
        &mut connection,
        "SELECT count(DISTINCT path)::VARCHAR FROM pintaildb_external_file_cache()",
    );
    // read_csv and read_blob read the same file
    assert_eq!(cached, "3");
    // a file of another ETag is read again
    http.put("t.csv", b"i,s\n10,a\n20,b\n30,c\n".to_vec());
    b.etags
        .lock()
        .unwrap()
        .insert("/t.csv".to_string(), "\"v2\"".to_string());
    assert_eq!(text(&mut connection, &queries[1].0), "60");
    assert!(gets() > 0);
    assert_eq!(text(&mut connection, &queries[1].0), "60");
    assert_eq!(gets(), 0);
    // without the cache, every query reads the server
    connection.query("SET enable_external_file_cache = false").unwrap();
    for (query, _) in &queries[1..] {
        text(&mut connection, query);
        assert!(gets() > 0, "{query}");
    }
}

#[test]
fn what_a_server_says_of_caching_decides_what_the_external_file_cache_keeps() {
    let http = TestServer::start();
    http.put("t.csv", b"i,s\n1,a\n2,b\n3,c\n".to_vec());
    let b = http.behaviour.clone();
    let gets = || b.gets.swap(0, Ordering::SeqCst);
    let query = format!("SELECT sum(i)::VARCHAR FROM read_csv('{}')", http.url("t.csv"));
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let twice = |connection: &mut pintaildb::Connection| {
        assert_eq!(text(connection, &query), "6");
        let first = gets();
        assert_eq!(text(connection, &query), "6");
        (first, gets())
    };
    // no ETag and no Last-Modified: what the server says of freshness decides (`IsValid` without validators)
    b.no_validators.store(true, Ordering::SeqCst);
    *b.cache_control.lock().unwrap() = Some("max-age=3600".to_string());
    let (first, second) = twice(&mut connection);
    assert!(first > 0);
    assert_eq!(second, 0, "a file fresh for an hour is read from the cache");
    // a file the server grants no freshness, with nothing to check it by, is read from the server each time
    let other = http.url("u.csv");
    http.put("u.csv", b"i\n1\n2\n3\n".to_vec());
    *b.cache_control.lock().unwrap() = None;
    let other_query = format!("SELECT sum(i)::VARCHAR FROM read_csv('{other}')");
    assert_eq!(text(&mut connection, &other_query), "6");
    gets();
    assert_eq!(text(&mut connection, &other_query), "6");
    assert!(gets() > 0, "nothing tells the cache the file is unchanged");
    // with an ETag, an answer that may not be stored is still read again (`IsCacheReuseProhibited`)
    b.no_validators.store(false, Ordering::SeqCst);
    *b.cache_control.lock().unwrap() = Some("no-store".to_string());
    http.put("v.csv", b"i\n1\n2\n3\n".to_vec());
    let stored = format!("SELECT sum(i)::VARCHAR FROM read_csv('{}')", http.url("v.csv"));
    assert_eq!(text(&mut connection, &stored), "6");
    gets();
    assert_eq!(text(&mut connection, &stored), "6");
    assert!(gets() > 0, "no-store keeps nothing");
    // a client that set enable_external_file_cache caches what servers send whatever they say of it
    // (`override_response_cache_policy`): the ETag then decides
    connection.query("SET enable_external_file_cache = true").unwrap();
    assert_eq!(text(&mut connection, &stored), "6");
    gets();
    assert_eq!(text(&mut connection, &stored), "6");
    assert_eq!(gets(), 0, "the override keeps the file");
    // an answer that varies by a header the request added of its own may not be reused (`VaryProhibitsReuse`)
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("SET extra_http_headers = MAP {'X-Tenant': 'a'}")
        .unwrap();
    // the test server writes the value after `Cache-Control: `, so a second header can follow on its own line
    *b.cache_control.lock().unwrap() = Some("max-age=3600\r\nVary: X-Tenant".to_string());
    assert_eq!(text(&mut connection, &stored), "6");
    gets();
    assert_eq!(text(&mut connection, &stored), "6");
    assert!(gets() > 0, "the answer varies by X-Tenant");
    *b.cache_control.lock().unwrap() = Some("max-age=3600".to_string());
    assert_eq!(text(&mut connection, &stored), "6");
    gets();
    assert_eq!(text(&mut connection, &stored), "6");
    assert_eq!(gets(), 0);
}

#[test]
fn a_cache_that_does_not_validate_reads_cached_files_without_opening_them() {
    let dir = std::env::temp_dir().join(format!("pintail-unvalidated-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT range AS i, range::VARCHAR AS s FROM range(20000)) TO '{}' (ROW_GROUP_SIZE 5000)",
            local.display()
        ))
        .unwrap();
    let parquet = std::fs::read(&local).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let http = TestServer::start();
    http.put("t.parquet", parquet);
    http.put("t.csv", b"i,s\n1,a\n2,b\n3,c\n".to_vec());
    http.put("t.json", b"{\"i\": 1}\n{\"i\": 2}\n{\"i\": 5}\n".to_vec());
    let b = http.behaviour.clone();
    let requests = || b.heads.swap(0, Ordering::SeqCst) + b.gets.swap(0, Ordering::SeqCst);
    let queries = [
        (
            format!("SELECT sum(i)::VARCHAR FROM '{}'", http.url("t.parquet")),
            "199990000",
        ),
        (
            format!("SELECT sum(i)::VARCHAR FROM read_csv('{}')", http.url("t.csv")),
            "6",
        ),
        (
            format!("SELECT sum(i)::VARCHAR FROM read_json('{}')", http.url("t.json")),
            "8",
        ),
        (
            format!("SELECT size::VARCHAR FROM read_blob('{}')", http.url("t.csv")),
            "16",
        ),
    ];
    connection
        .query("SET validate_external_file_cache = 'NO_VALIDATION'")
        .unwrap();
    for (query, expected) in &queries {
        assert_eq!(text(&mut connection, query), *expected, "{query}");
    }
    assert!(requests() > 0);
    // `CachingFileHandle`: a file the cache holds and does not validate is not opened, so not even a HEAD is sent
    for (query, expected) in &queries {
        assert_eq!(text(&mut connection, query), *expected, "{query}");
        assert_eq!(requests(), 0, "{query}");
    }
    // so a file that changed is read as it was cached
    http.put("t.csv", b"i,s\n10,a\n20,b\n30,c\n".to_vec());
    b.etags
        .lock()
        .unwrap()
        .insert("/t.csv".to_string(), "\"v2\"".to_string());
    assert_eq!(text(&mut connection, &queries[1].0), "6");
    assert_eq!(requests(), 0);
    // a cache that validates remote files opens them to check them
    connection
        .query("SET validate_external_file_cache = 'VALIDATE_REMOTE'")
        .unwrap();
    assert_eq!(text(&mut connection, &queries[1].0), "60");
    assert!(b.heads.swap(0, Ordering::SeqCst) > 0);
    b.gets.swap(0, Ordering::SeqCst);
    assert_eq!(text(&mut connection, &queries[0].0), "199990000");
    assert!(b.heads.swap(0, Ordering::SeqCst) > 0);
    assert_eq!(b.gets.swap(0, Ordering::SeqCst), 0);
}

#[test]
fn workers_in_the_process_read_s3_as_the_session_does() {
    use pintaildb_core::execution::exchange::forced::with_forced_partitions;
    let server = TestServer::start();
    server.put("bucket/a.csv", b"g,i\n1,10\n2,20\n1,30\n".to_vec());
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let workers = std::sync::Arc::new(database.local_workers(2, 2));
    connection.set_workers(Some(workers.clone()));
    // settings of this session alone
    connection
        .query(&format!(
            "SET s3_access_key_id = 'key'; SET s3_secret_access_key = 'secret'; SET s3_region = 'eu-west-1'; \
             SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'",
            server.port
        ))
        .unwrap();
    let sum = with_forced_partitions(Some(3), || {
        text(
            &mut connection,
            "SELECT string_agg(g || '=' || n, ',' ORDER BY g) FROM (SELECT g, sum(i) AS n FROM 's3://bucket/a.csv' \
             GROUP BY g)",
        )
    });
    assert_eq!(sum, "1=40,2=20");
    assert!(workers.envelopes_sent() > 0);
}

/// With `enable_external_access` off, a pattern in `allowed_paths` reads the files that its listing gives, page by page,
/// also where the file cache has them; a file of it by its own name is refused without a request.
#[test]
fn an_allowed_remote_pattern_reads_what_it_lists() {
    let server = TestServer::start();
    for i in 0..5 {
        server.put(&format!("bucket/in/{i}.csv"), format!("i\n{i}\n").into_bytes());
    }
    server.put("bucket/out/9.csv", b"i\n9\n".to_vec());
    server.behaviour.list_page_size.store(2, Ordering::SeqCst);
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "eu-west-1".into(),
    });
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET allowed_paths = ['s3://bucket/in/*.csv']; SET enable_external_access = false",
            server.port
        ))
        .unwrap();
    for sql in [
        "SELECT sum(i) FROM 's3://bucket/in/*.csv'",
        "SELECT sum(i) FROM read_csv('s3://bucket/in/*.csv')",
        "SELECT sum(i) FROM read_csv(['s3://bucket/in/*.csv'])",
    ] {
        assert_eq!(text(&mut connection, sql), "10", "{sql}");
    }
    server.behaviour.requests.lock().unwrap().clear();
    for path in [
        "s3://bucket/in/1.csv",
        "s3://bucket/in/[12].csv",
        "s3://bucket/out/9.csv",
    ] {
        for sql in [
            format!("FROM '{path}'"),
            format!("FROM read_csv('{path}')"),
            format!("FROM read_text('{path}')"),
        ] {
            let message = error(&mut connection, &sql);
            assert!(
                message.contains(&format!("Permission Error: Cannot access file \"{path}\"")),
                "{sql}: {message}"
            );
        }
    }
    assert!(server.behaviour.requests.lock().unwrap().is_empty());
    let message = error(
        &mut connection,
        "FROM read_csv('s3://bucket/in/*.csv') UNION ALL FROM read_csv('s3://bucket/in/1.csv')",
    );
    assert!(
        message.contains("Cannot access file \"s3://bucket/in/1.csv\""),
        "{message}"
    );
}

/// What a scan of partitioned files lists: every page where a later file could change what the bind finds, and no more
/// than a query reads where none could. A file with other partitions is then the error of the scan that comes to it.
#[test]
fn a_partitioned_glob_lists_no_further_than_its_types_need() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    // 1200 files of one partition key, 400 a partition, and the last partition's value is no number
    for file in 0..1200 {
        let partition = ["1", "2", "x"][file / 400];
        for extension in ["csv", "json"] {
            let data = if extension == "csv" {
                format!("i\n{file}\n")
            } else {
                format!("{{\"i\": {file}}}\n")
            };
            server.put(
                &format!("bucket/{extension}/k={partition}/f{file:04}.{extension}"),
                data.into_bytes(),
            );
        }
    }
    // the first partition is a word, so no later one changes the type
    for file in 0..300 {
        server.put(
            &format!("bucket/words/k=w{}/f{file:04}.csv", file / 100),
            format!("i\n{file}\n").into_bytes(),
        );
    }
    // the second page has a file of another key, and 300 files follow it
    for file in 0..500 {
        let key = if file == 150 { "other" } else { "k" };
        server.put(
            &format!("bucket/mixed/d{file:04}/{key}=1/f.csv"),
            format!("i\n{file}\n").into_bytes(),
        );
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "SET enable_external_file_cache = false; \
             CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false",
            server.port
        ))
        .unwrap();
    let mut run = |query: &str| {
        b.lists.store(0, Ordering::SeqCst);
        let result = connection.query(query);
        let lists = b.lists.load(Ordering::SeqCst);
        let first = result.map(|result| {
            (0..result.row_count())
                .map(|row| result.value(0, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join(",")
        });
        (first.map_err(|error| error.to_string()), lists)
    };
    let ok = |text: &str, lists: usize| (Ok(text.to_string()), lists);
    for extension in ["csv", "json"] {
        let scan = |options: &str| format!("read_{extension}('s3://bucket/{extension}/*/*.{extension}'{options})");
        // the type is worked out of every value, and the last ones are no numbers
        let query = format!("SELECT typeof(k) || k FROM {} LIMIT 1", scan(""));
        assert_eq!(run(&query), ok("VARCHAR1", 12), "{extension}");
        // given, or not detected: one page
        let query = format!(
            "SELECT typeof(k) || k FROM {} LIMIT 1",
            scan(", hive_types = {'k': 'VARCHAR'}")
        );
        assert_eq!(run(&query), ok("VARCHAR1", 1), "{extension}");
        let query = format!(
            "SELECT typeof(k) || k FROM {} LIMIT 1",
            scan(", hive_partitioning = true, hive_types_autocast = false")
        );
        assert_eq!(run(&query), ok("VARCHAR1", 1), "{extension}");
        // and every file is still read, on one thread and on several
        for threads in [1, 4] {
            let query = format!(
                "SELECT k || ' ' || count(*) || ' ' || sum(i) FROM {} GROUP BY k ORDER BY k",
                scan(", hive_types = {'k': 'VARCHAR'}")
            );
            run(&format!("SET threads = {threads}")).0.unwrap();
            assert_eq!(
                run(&query),
                ok("1 400 79800,2 400 239800,x 400 399800", 12),
                "{extension}"
            );
        }
        // a filter on the partition leaves out the files of the others, and the rest of their pages: one page of the
        // first, four of the second, one of the third, and one that finds nothing after it
        let query = format!(
            "SELECT count(*) || ' ' || min(i) FROM {} WHERE k = '2'",
            scan(", hive_types = {'k': 'VARCHAR'}")
        );
        assert_eq!(run(&query), ok("400 400", 7), "{extension}");
        // an unknown partition is the bind's error
        let (result, lists) = run(&format!("SELECT * FROM {}", scan(", hive_types = {'q': 'VARCHAR'}")));
        assert!(result.unwrap_err().contains("Unknown hive_type: \"q\""), "{extension}");
        assert!(lists <= 12, "{extension}");
    }
    // asked for and not detected to the end: the first value settles the type
    let words = "read_csv('s3://bucket/words/*/*.csv', hive_partitioning = true)";
    assert_eq!(run(&format!("SELECT k FROM {words} LIMIT 1")), ok("w0", 1));
    // detected, whether there are partitions at all takes every file
    assert_eq!(
        run("SELECT k FROM read_csv('s3://bucket/words/*/*.csv') LIMIT 1"),
        ok("w0", 3)
    );
    // files that differ have no partitions, which the second page tells
    assert_eq!(
        run("SELECT i FROM read_csv('s3://bucket/mixed/*/*/*.csv') LIMIT 1"),
        ok("0", 2)
    );
    // asked for, they are an error: the bind's, or that of the scan that comes to the file
    let mixed = "read_csv('s3://bucket/mixed/*/*/*.csv', hive_types = {'k': 'INTEGER'})";
    assert_eq!(run(&format!("SELECT k FROM {mixed} LIMIT 1")), ok("1", 1));
    let mismatch = "Hive partition mismatch between file \"s3://bucket/mixed/d0000/k=1/f.csv\" and \
                    \"s3://bucket/mixed/d0150/other=1/f.csv\": key \"k\" not found";
    for query in [
        format!("SELECT count(*) FROM {mixed}"),
        format!("SELECT sum(i) FROM {mixed} WHERE k = 1"),
        "SELECT i FROM read_csv('s3://bucket/mixed/*/*/*.csv', hive_partitioning = true) LIMIT 1".to_string(),
    ] {
        let (result, lists) = run(&query);
        let message = result.unwrap_err();
        assert!(message.contains(mismatch), "{query}: {message}");
        assert!(lists <= 2, "{query}: {lists}");
    }
}

/// `union_by_name` reads the schemas of the files on the query's threads while the glob is still listed, and gives
/// the same schema and errors as on one thread.
#[test]
fn union_by_name_reads_the_schemas_while_the_glob_is_listed() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    let dir = std::env::temp_dir().join(format!("pintail-union-glob-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // three schemas, taken in turn: their columns come in the order of the files
    let selects = ["1::INTEGER AS a", "2::BIGINT AS a, 'x' AS b", "3.5::DOUBLE AS c"];
    let mut parquet = Vec::new();
    for (at, select) in selects.iter().enumerate() {
        let local = dir.join(format!("{at}.parquet"));
        connection
            .query(&format!("COPY (SELECT {select}) TO '{}'", local.display()))
            .unwrap();
        parquet.push(std::fs::read(&local).unwrap());
    }
    let _ = std::fs::remove_dir_all(&dir);
    let csv = ["a\n1\n", "a,b\n2,x\n", "c\n3.5\n"];
    for file in 0..600 {
        server.put(&format!("bucket/p/f{file:04}.parquet"), parquet[file % 3].clone());
        server.put(&format!("bucket/c/f{file:04}.csv"), csv[file % 3].as_bytes().to_vec());
        // two files that are no parquet files, of which the first is the error
        let data = if file == 250 || file == 251 {
            b"not a parquet file, but longer than a footer".to_vec()
        } else {
            parquet[0].clone()
        };
        server.put(&format!("bucket/bad/f{file:04}.parquet"), data);
    }
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    connection
        .query(&format!(
            "SET enable_external_file_cache = false; \
             CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET s3_allow_recursive_globbing = false",
            server.port
        ))
        .unwrap();
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for scan in [
            "read_parquet('s3://bucket/p/*.parquet'",
            "read_csv('s3://bucket/c/*.csv'",
        ] {
            b.lists.store(0, Ordering::SeqCst);
            b.targets.lock().unwrap().clear();
            let result = connection
                .query(&format!(
                    "SELECT string_agg(column_name || ' ' || column_type, ',') FROM \
                     (DESCRIBE SELECT * FROM {scan}, union_by_name = true))"
                ))
                .unwrap();
            assert_eq!(
                result.value(0, 0).try_to_string().unwrap(),
                "a BIGINT,b VARCHAR,c DOUBLE",
                "{scan}, {threads} threads"
            );
            assert_eq!(b.lists.load(Ordering::SeqCst), 6, "{scan}");
            // the files of the first page are read before the last page is listed
            let targets = b.targets.lock().unwrap().clone();
            let last_list = targets.iter().rposition(|t| t.contains("list-type=2")).unwrap();
            let third = targets.iter().position(|t| t.contains("f0002.")).unwrap();
            assert!(third < last_list, "{scan}, {threads} threads");
            let result = connection
                .query(&format!(
                    "SELECT count(a) || ' ' || count(b) || ' ' || sum(c) || ' ' || sum(a) FROM {scan}, union_by_name = true)"
                ))
                .unwrap();
            assert_eq!(
                result.value(0, 0).try_to_string().unwrap(),
                "400 200 700.0 600",
                "{scan}, {threads} threads"
            );
        }
        let message = connection
            .query("SELECT * FROM read_parquet('s3://bucket/bad/*.parquet', union_by_name = true)")
            .unwrap_err()
            .to_string();
        assert!(message.contains("f0250.parquet"), "{threads} threads: {message}");
    }
}

/// A filter on a hive partition lists only the directories it allows, where the types are known before every file is
/// found: by directory it goes into no other, and flat it skips from a page that ends in another to what is after it.
/// The rows are those of the whole listing.
#[test]
fn a_partition_filter_lists_only_the_directories_it_allows() {
    let server = TestServer::start();
    *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
        key_id: "key".into(),
        secret: "secret".into(),
        region: "us-east-1".into(),
    });
    // 10 years of 2 months of 150 files, `i` the number of the file
    for file in 0..3000 {
        let (year, month) = (2000 + file / 300, 1 + file % 300 / 150);
        server.put(
            &format!("bucket/csv/y={year}/m={month}/f{file:04}.csv"),
            format!("i\n{file}\n").into_bytes(),
        );
        if file < 1500 {
            server.put(
                &format!("bucket/json/y={year}/m={month}/f{file:04}.json"),
                format!("{{\"i\": {file}}}\n").into_bytes(),
            );
        }
    }
    // a partition whose value is no number, after the others
    server.put("bucket/odd/y=1/f.csv", b"i\n1\n".to_vec());
    for file in 0..300 {
        server.put(&format!("bucket/odd/y=2/f{file:03}.csv"), b"i\n2\n".to_vec());
    }
    server.put("bucket/odd/y=x/f.csv", b"i\n3\n".to_vec());
    let b = &server.behaviour;
    b.list_page_size.store(100, Ordering::SeqCst);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "SET enable_external_file_cache = false; \
             CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'us-east-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path'); \
             SET async_threads = 1",
            server.port
        ))
        .unwrap();
    let mut run = |query: &str| {
        b.lists.store(0, Ordering::SeqCst);
        b.targets.lock().unwrap().clear();
        let result = connection.query(query);
        let lists = b.lists.load(Ordering::SeqCst);
        let first = result.map(|result| {
            (0..result.row_count())
                .map(|row| {
                    let columns = (0..result.column_count())
                        .map(|column| result.value(column, row).try_to_string().unwrap())
                        .collect::<Vec<_>>();
                    columns.join(" ")
                })
                .collect::<Vec<_>>()
                .join(",")
        });
        (first.map_err(|error| error.to_string()), lists)
    };
    let typed = "hive_types = {'y': 'INTEGER', 'm': 'INTEGER'}";
    let csv = format!("read_csv('s3://bucket/csv/*/*/*.csv', {typed})");
    let json = format!("read_json('s3://bucket/json/*/*/*.json', {typed})");
    let sums = "count(*), min(i), max(i)";
    for flat in [true, false] {
        run(&format!("SET s3_allow_recursive_globbing = {}", !flat)).0.unwrap();
        // every page: 30, or by directory more
        let (all, whole) = run(&format!("SELECT {sums} FROM {csv}"));
        assert_eq!(all.unwrap(), "3000 0 2999");
        assert!(whole >= 30, "{flat}: {whole}");
        for (filter, rows, most) in [
            // the first page, one for each of the years before 2005 but the first, three of 2005, one of each after it
            ("y = 2005", "300 1500 1799", 14),
            ("y = 2005 AND m = 2", "150 1650 1799", 14),
            ("y >= 2008", "600 2400 2999", 16),
            ("y IN (2001, 2003)", "600 300 1199", 17),
            // read in the order of the files, whatever is left out before them
            ("y = 2000 AND m = 1", "150 0 149", 13),
            // a filter that doesn't read partitions alone rules out no directory
            ("y + i = 2005", "1 5 5", usize::MAX),
            // nor does one that reads a partition below it before that one
            ("y = 2009 OR m = 3", "300 2700 2999", usize::MAX),
            ("y = 1999", "0 NULL NULL", 13),
        ] {
            let (result, lists) = run(&format!("SELECT {sums} FROM {csv} WHERE {filter}"));
            assert_eq!(result.unwrap(), rows, "{flat}: {filter}");
            assert!(lists <= most, "{flat}: {filter}: {lists} lists");
        }
        let (result, lists) = run(&format!("SELECT {sums} FROM {json} WHERE y = 2003"));
        assert_eq!(result.unwrap(), "300 900 1199");
        assert!(lists <= 9, "{flat}: {lists}");
        // two scans of one query, each with a filter of its own or none
        let (result, _) = run(&format!(
            "WITH t AS NOT MATERIALIZED (FROM {csv}) SELECT (SELECT count(*) FROM t WHERE y = 2001), \
             (SELECT count(*) FROM t), (SELECT count(*) FROM t WHERE y = 2002 AND m = 1)"
        ));
        assert_eq!(result.unwrap(), "300 3000 150");
        // a second pattern whose every directory is left out is no pattern without files
        let (result, _) = run(&format!(
            "SELECT {sums} FROM read_csv(['s3://bucket/csv/y=2001/*/*.csv', 's3://bucket/csv/y=200[2-9]/*/*.csv'], \
             {typed}) WHERE y = 2001"
        ));
        assert_eq!(result.unwrap(), "300 300 599", "{flat}");
        // types not given take every file
        let (result, lists) = run(&format!(
            "SELECT {sums} FROM read_csv('s3://bucket/csv/*/*/*.csv') WHERE y = 2005"
        ));
        assert_eq!(result.unwrap(), "300 1500 1799");
        assert!(lists >= 30, "{flat}: {lists}");
        // EXPLAIN tells how many files there are in all only if they were listed
        let plan = run(&format!("EXPLAIN SELECT i FROM {csv} WHERE y = 2005")).0.unwrap();
        assert!(plan.contains("File Filters") && plan.contains("300"), "{plan}");
        assert!(!plan.contains("300/"), "{plan}");
        let plan = run("EXPLAIN SELECT i FROM read_csv('s3://bucket/csv/*/*/*.csv') WHERE y = 2005")
            .0
            .unwrap();
        assert!(plan.contains("300/3000"), "{plan}");
        // a partition that can't be cast is the query's error unless another filter leaves it out
        let odd = "read_csv('s3://bucket/odd/*/*.csv', hive_types = {'y': 'INTEGER'})";
        let (result, _) = run(&format!("SELECT count(*) FROM {odd} WHERE y = 1"));
        assert!(result.unwrap_err().contains("Unable to cast 'x'"), "{flat}");
    }
    // a server that takes no notice of `start-after` lists all, once, and one page more to find out
    run("SET s3_allow_recursive_globbing = false").0.unwrap();
    b.ignore_start_after.store(true, Ordering::SeqCst);
    let (result, lists) = run(&format!("SELECT {sums} FROM {csv} WHERE y = 2005"));
    assert_eq!((result.unwrap().as_str(), lists), ("300 1500 1799", 31));
}

/// Remote files are read further ahead than their charge admits, however a query names them: by a pattern, through a
/// view and as a prepared statement.
#[test]
fn files_of_a_pattern_are_read_further_ahead() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let server = TestServer::start();
    for part in 0..2 {
        let path = std::env::temp_dir().join(format!("pintaildb-ahead-{}-{part}.parquet", std::process::id()));
        let name = path.display();
        connection
            .query(&format!(
                "COPY (SELECT i, hash(i) AS h FROM range(200000) r(i)) TO '{name}' (FORMAT parquet, ROW_GROUP_SIZE 4096)"
            ))
            .unwrap();
        server.put(&format!("bucket/ahead/{part}.parquet"), std::fs::read(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
    }
    let address = server.url("");
    let address = address.trim_start_matches("http://").trim_end_matches('/');
    // an eighth of the limit is for reading ahead: three row groups at their least charge of 16 MiB
    connection
        .query(&format!(
            "SET s3_endpoint = '{address}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET enable_external_file_cache = false; SET threads = 1; SET async_threads = 64; SET memory_limit = '400MB'; \
             CREATE VIEW ahead AS FROM 's3://bucket/ahead/*.parquet'; \
             PREPARE ahead AS SELECT sum(h % 2 + i) FROM 's3://bucket/ahead/*.parquet'"
        ))
        .unwrap();
    // long against what a busy machine adds to a request, as a scan reads no further ahead once its reads get slower,
    // and against the decoding of a row group, as it does so only where it waits for reads
    server.behaviour.get_delay_ms.store(100, Ordering::SeqCst);
    let mut most = |sql: &str| {
        server.behaviour.most_gets_in_flight.store(0, Ordering::SeqCst);
        connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        server.behaviour.most_gets_in_flight.load(Ordering::SeqCst)
    };
    for sql in [
        "SELECT sum(h % 2 + i) FROM 's3://bucket/ahead/*.parquet'",
        "SELECT sum(h % 2 + i) FROM ahead",
        "EXECUTE ahead",
    ] {
        let at_once = most(sql);
        // the charge alone gives four: those three, and the one the scan waits for
        assert!(at_once > 8, "{at_once} at once: {sql}");
    }
}

/// A key that expires while a read is stuck: S3 refuses the repeat, the secret is refreshed, and the query goes on.
#[test]
fn a_stuck_read_whose_key_expires_is_signed_anew() {
    let server = TestServer::start();
    let accept = |key: &str| {
        *server.behaviour.credentials.lock().unwrap() = Some(S3Credentials {
            key_id: key.into(),
            secret: "secret".into(),
            region: "us-east-1".into(),
        });
    };
    accept("old");
    let numbers: String = (0..5000).map(|i| format!("{i}\n")).collect();
    server.put("bucket/a.csv", format!("i\n{numbers}").into_bytes());
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!(
            "SET s3_endpoint = '127.0.0.1:{}'; SET s3_use_ssl = false; SET s3_url_style = 'path'; \
             SET s3_region = 'us-east-1'; \
             CREATE SECRET s (TYPE s3, KEY_ID 'old', SECRET 'secret', \
             REFRESH_INFO MAP {{'KEY_ID': 'new', 'SECRET': 'secret'}})",
            server.port
        ))
        .unwrap();
    *server.behaviour.hang_next.lock().unwrap() = Some((Some(100), 1));
    let start = std::time::Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while server.behaviour.hanging.load(Ordering::SeqCst) == 0 {
                assert!(start.elapsed().as_secs() < 25, "no read got stuck");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            accept("new");
        });
        assert_eq!(
            text(&mut connection, "SELECT sum(i) FROM 's3://bucket/a.csv'"),
            "12497500"
        );
    });
    assert!(start.elapsed().as_secs() < 25, "{:?}", start.elapsed());
}

/// What is signed, or has a token, is for the store the secret names: a redirect to another server is an error that
/// names it, for reads and writes, and nothing is sent there. Without credentials a read follows it.
#[test]
fn a_store_s_redirect_to_another_server_gets_no_credentials() {
    let (server, other) = (TestServer::start(), TestServer::start());
    other.put("bucket/t.csv", b"i\n1\n2\n".to_vec());
    for name in ["t.csv", "out.csv"] {
        let path = format!("bucket/{name}");
        let mut redirects = server.behaviour.redirects.lock().unwrap();
        redirects.insert(format!("/{path}"), other.url(&path));
    }
    // one that names the server without a scheme
    server.behaviour.redirects.lock().unwrap().insert(
        "/bucket/bare.csv".into(),
        format!("//127.0.0.1:{}/bucket/t.csv", other.port),
    );
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("SET enable_external_file_cache = false; SET enable_http_metadata_cache = false")
        .unwrap();
    let there = format!("http://127.0.0.1:{}", other.port);
    for (kind, scheme, credentials) in [
        ("s3", "s3", "KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', "),
        ("gcs", "gs", "BEARER_TOKEN 'token', "),
        ("s3", "s3", ""),
    ] {
        connection
            .query(&format!(
                "CREATE OR REPLACE SECRET s (TYPE {kind}, {credentials}ENDPOINT '127.0.0.1:{}', USE_SSL false, \
                 URL_STYLE 'path')",
                server.port
            ))
            .unwrap();
        let read = format!("SELECT sum(i) FROM '{scheme}://bucket/t.csv'");
        let write = format!("COPY (SELECT 1 AS i) TO '{scheme}://bucket/out.csv'");
        let bare = read.replace("t.csv", "bare.csv");
        if credentials.is_empty() {
            assert_eq!(text(&mut connection, &read), "3");
            assert_eq!(text(&mut connection, &bare), "3");
            assert!(!other.behaviour.requests.lock().unwrap().is_empty());
            continue;
        }
        for sql in [&read, &write, &bare] {
            let message = error(&mut connection, sql);
            assert!(
                !message.contains("token") && message.contains("The store redirected") && message.contains(&there),
                "{kind}, {sql}: {message}"
            );
        }
        assert!(other.behaviour.requests.lock().unwrap().is_empty(), "{kind}");
        connection.query("DROP SECRET s").unwrap();
    }
}

/// A write that the store redirects elsewhere ends at once: each of its requests is sent once, to the store alone. In one
/// PUT, and in a multipart upload where the first request or a part is redirected.
#[test]
fn a_write_that_is_redirected_is_not_tried_again() {
    let (server, other) = (TestServer::start(), TestServer::start());
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE SECRET s (TYPE s3, KEY_ID 'key', SECRET 'secret', REGION 'eu-west-1', \
             ENDPOINT '127.0.0.1:{}', USE_SSL false, URL_STYLE 'path')",
            server.port
        ))
        .unwrap();
    // 12 MB are more than one part
    for (name, redirected, rows, posts) in [
        ("small.csv", "PUT ", 1, 0),
        ("first.csv", "", 120_000, 1),
        ("part.csv", "PUT ", 120_000, 1),
    ] {
        let path = format!("bucket/{name}");
        let redirects = &server.behaviour.redirects;
        redirects
            .lock()
            .unwrap()
            .insert(format!("{redirected}/{path}"), other.url(&path));
        let message = error(
            &mut connection,
            &format!("COPY (SELECT repeat('x', 100) AS s FROM range({rows})) TO 's3://{path}'"),
        );
        assert!(message.contains("The store redirected"), "{name}: {message}");
        let requests = std::mem::take(&mut *server.behaviour.requests.lock().unwrap());
        let targets = std::mem::take(&mut *server.behaviour.targets.lock().unwrap());
        let of = |method: &str| {
            let mut sent: Vec<&String> = requests
                .iter()
                .zip(&targets)
                .filter(|((sent, _), _)| sent == method)
                .map(|(_, target)| target)
                .collect();
            sent.sort_unstable();
            sent
        };
        assert_eq!(of("POST").len(), posts, "{name}: {targets:?}");
        let puts = of("PUT");
        assert_eq!(puts.is_empty(), redirected.is_empty(), "{name}: {targets:?}");
        assert!(puts.windows(2).all(|two| two[0] != two[1]), "{name}: {puts:?}");
        assert!(other.behaviour.requests.lock().unwrap().is_empty(), "{name}");
    }
}
