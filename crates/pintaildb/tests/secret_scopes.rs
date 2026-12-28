//! Which files a secret is used for.

use pintaildb::{Connection, Database};

fn secret_of(connection: &mut Connection, path: &str) -> String {
    let sql = format!("SELECT coalesce(max(name), 'none') FROM which_secret('{path}', 'http')");
    let result = connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn a_secret_of_a_host_or_bucket_is_not_used_for_another_that_starts_alike() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for (name, scope) in [
        ("port", "http://127.0.0.1:18081"),
        ("host", "https://trusted.example"),
        ("file", "https://trusted.example/data/file.csv"),
        ("bucket", "s3://trusted-bucket"),
        ("folder", "s3://trusted-bucket/data/file"),
        ("scheme", "gcs://"),
    ] {
        c.query(&format!("CREATE SECRET {name} (TYPE http, SCOPE '{scope}')"))
            .unwrap();
    }
    for (path, secret) in [
        ("http://127.0.0.1:18081", "port"),
        ("http://127.0.0.1:18081/file.csv", "port"),
        ("http://127.0.0.1:180819/file.csv", "none"),
        ("http://127.0.0.1:18081@127.0.0.1:18082/steal", "none"),
        ("https://trusted.example/path@other.example/file.csv", "host"),
        ("https://trusted.example@other.example/steal", "none"),
        ("https://trusted.example.other.example/steal", "none"),
        ("https://trusted.example/data/file.csv?token=x", "file"),
        ("s3://trusted-bucket/other.csv", "bucket"),
        ("s3://trusted-bucket/data/file.parquet", "folder"),
        ("s3://trusted-bucket-other/file.csv", "none"),
        ("gcs://any/file.csv", "scheme"),
    ] {
        assert_eq!(secret_of(&mut c, path), secret, "{path}");
    }
}
