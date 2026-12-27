//! `md5`, `md5_number`, `sha1`, `sha256`, `hex` and `to_base64`: around the sizes where a digest takes another block, and
//! over the kinds of vectors an argument comes in. The expected text comes from the C++ baseline v2.0.1.

use pintaildb::Database;

fn rows(sql: &str) -> Vec<Vec<String>> {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let result = connection.query(sql).unwrap();
    (0..result.collection.len())
        .map(|row| {
            let values = result.collection.row(row).unwrap();
            values
                .iter()
                .map(|value| {
                    if value.is_null() {
                        "NULL".into()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

#[test]
fn digests_around_the_block_size() {
    let expected = [
        (
            0,
            "d41d8cd98f00b204e9800998ecf8427e",
            "da39a3ee5e6b4b0d3255bfef95601890afd80709",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            55,
            "ef1772b6dff9a122358552954ad0df65",
            "c1c8bbdc22796e28c0e15163d20899b65621d65a",
            "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
        ),
        (
            56,
            "3b0c8ac703f828b04c6c197006d17218",
            "c2db330f6083854c99d4b5bfb6e8f29f201be699",
            "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
        ),
        (
            63,
            "b06521f39153d618550606be297466d5",
            "03f09f5b158a7a8cdad920bddc29b81c18a551f5",
            "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
        ),
        (
            64,
            "014842d480b571495a4a0363793f7367",
            "0098ba824b5c16427bd7a1122a5a442a25ec644d",
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
        ),
        (
            65,
            "c743a45e0d2e6a95cb859adae0248435",
            "11655326c708d70319be2610e8a57d9a5b959d3b",
            "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0",
        ),
        (
            1000,
            "cabe45dcc9ae5b66ba86600cca6b8ba8",
            "291e9a6c66994949b57ba5e650361e98fc36b1ba",
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
        ),
    ];
    for (length, md5, sha1, sha256) in expected {
        let sql = format!(
            "SELECT md5(s), sha1(s), sha256(s) FROM (SELECT repeat('a', {length} + i - i) AS s FROM range(1) r(i))"
        );
        assert_eq!(rows(&sql), [[md5, sha1, sha256]], "{length} bytes");
    }
}

#[test]
fn blobs_and_nulls() {
    let sql = "SELECT md5(b), md5_number(b), sha1(b), hex(b), to_base64(b) \
               FROM (VALUES ('\\x00\\xFF\\x80\\x7F'::BLOB), (''::BLOB), (NULL), ('\\xFE\\x01'::BLOB), ('\\xFF\\xFF\\xFF'::BLOB)) v(b)";
    assert_eq!(
        rows(sql),
        [
            [
                "35913419231430075897c28e5e159b65",
                "135057267009580472176439942424558866741",
                "20e828176973e578f91799f8cf0f41514b3355e9",
                "00FF807F",
                "AP+Afw=="
            ],
            [
                "d41d8cd98f00b204e9800998ecf8427e",
                "167830467844043968176572005485231480276",
                "da39a3ee5e6b4b0d3255bfef95601890afd80709",
                "",
                ""
            ],
            ["NULL", "NULL", "NULL", "NULL", "NULL"],
            [
                "07e32bd6ac78dbf4cf9b9374a9e82639",
                "75968021985030749341296645530234643207",
                "1b6dae7d682d6efe9918a582badb7435e44de50f",
                "FE01",
                "/gE="
            ],
            [
                "8597d4e7e65352a302b63e07bc01a7da",
                "290638851836033340829287877501831649157",
                "78670e88a9c2c711124471d2f24a8dbc8ce5dba9",
                "FFFFFF",
                "////"
            ],
        ]
    );
}

#[test]
fn constants_and_repeated_texts() {
    assert_eq!(
        rows("SELECT md5('abc'), md5(NULL), sha1(NULL), sha256(NULL), hex('J\u{e9}'), to_base64(encode('abcd'))"),
        [[
            "900150983cd24fb0d6963f7d28e17f72",
            "NULL",
            "NULL",
            "NULL",
            "4AC3A9",
            "YWJjZA=="
        ]]
    );
    // a column read with its dictionary, with rows left out by a filter
    let sql = "CREATE TABLE t AS SELECT i, CASE i % 3 WHEN 0 THEN NULL WHEN 1 THEN 'abc' ELSE '' END AS s \
               FROM range(6000) r(i); \
               SELECT md5(s), hex(s), count(*) FROM t WHERE i % 2 = 0 GROUP BY ALL ORDER BY ALL NULLS LAST";
    assert_eq!(
        rows(sql),
        [
            ["900150983cd24fb0d6963f7d28e17f72", "616263", "1000"],
            ["d41d8cd98f00b204e9800998ecf8427e", "", "1000"],
            ["NULL", "NULL", "1000"],
        ]
    );
}

/// Base64 around the lengths where its text is no longer inlined (9 bytes give 12 characters) and where it is no longer
/// made in an array of fixed size (24 give 32), a longer text before shorter ones, with NULL between them.
#[test]
fn base64_of_every_length() {
    let expected = [
        "NULL",
        "eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4",
        "eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eA==",
        "eHh4eHh4eHh4",
        "eHh4eHh4eHh4eA==",
        "eHh4eHh4eA==",
        "eHh4eHg=",
        "eA==",
        "",
    ];
    let sql = "SELECT to_base64(encode(repeat('x', n))) FROM (VALUES (0, NULL), (1, 24), (2, 25), (3, 9), (4, 10), \
               (5, 7), (6, 5), (7, 1), (8, 0)) v(i, n) ORDER BY i";
    assert_eq!(rows(sql), expected.map(|text| vec![text]));
    let sql = "SELECT count(*), count(*) FILTER (from_base64(to_base64(b)) = b AND length(to_base64(b)) = (n + 2) // 3 * 4) \
               FROM (SELECT n, encode(left(repeat(md5(n::VARCHAR), 10), n)) AS b FROM range(200, -1, -1) r(n))";
    assert_eq!(rows(sql), [["201", "201"]]);
}

/// A stored column is read with its dictionary, which functions go through by entry only where texts repeat.
#[test]
fn stored_texts_give_what_computed_ones_do() {
    let file = std::env::temp_dir().join(format!("pintaildb-digests-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let computed = "(SELECT i, i::VARCHAR AS a, (i // 2)::VARCHAR AS b, (i % 1000)::VARCHAR AS c, \
                     (CASE WHEN i % 7 > 0 THEN i END)::VARCHAR AS d FROM range(150000) r(i))";
    {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        let mut rows = |sql: String| {
            let result = connection.query(&sql).unwrap();
            (0..result.collection.len())
                .map(|row| result.collection.row(row).unwrap())
                .collect::<Vec<_>>()
        };
        rows(format!("ATTACH '{}' AS stored", file.display()));
        rows(format!("CREATE TABLE stored.t AS FROM {computed}"));
        rows("CHECKPOINT stored".into());
        let compression = rows(
            "SELECT DISTINCT compression FROM pragma_storage_info('stored.t') WHERE segment_type = 'VARCHAR'".into(),
        );
        assert_eq!(compression.len(), 1);
        assert_eq!(compression[0][0].try_to_string().unwrap(), "DICT_FSST");
        for column in ["a", "b", "c", "d"] {
            let mut of = |from: &str| {
                rows(format!(
                    "SELECT i, md5({column}), hex({column}), encode({column}), {column} < '5' FROM {from} \
                     WHERE i % 10007 = 0 OR md5({column}) < '0008' ORDER BY i"
                ))
            };
            let (found, expected) = (of("stored.t"), of(computed));
            assert!(expected.len() >= 15, "{column}");
            assert_eq!(found, expected, "{column}");
        }
        rows("DETACH stored".into());
    }
    std::fs::remove_file(&file).unwrap();
}
