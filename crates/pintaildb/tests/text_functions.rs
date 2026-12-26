//! `upper`, `lower`, `reverse`, `trim`, `hex` of integers, `unhex`, `from_base64` and `decode`, where characters change
//! their length or what counts as a space or a character matters, and over the kinds of vectors an argument comes in. The
//! expected text comes from the C++ baseline v2.0.1.

use pintaildb::Database;

fn text(sql: &str) -> String {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let result = connection.query(sql).unwrap();
    result.collection.row(0).unwrap()[0].try_to_string().unwrap()
}

#[test]
fn trim_takes_spaces_and_no_other_white_space() {
    // Unicode's category Zs
    for space in [
        0x20, 0xa0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a,
        0x202f, 0x205f, 0x3000,
    ] {
        let trims = |function: &str| text(&format!("SELECT {function}(chr({space}) || 'a b' || chr({space}))"));
        let c = char::from_u32(space).unwrap();
        assert_eq!(trims("trim"), "a b", "U+{space:04X}");
        assert_eq!(trims("ltrim"), format!("a b{c}"), "U+{space:04X}");
        assert_eq!(trims("rtrim"), format!("{c}a b"), "U+{space:04X}");
    }
    for kept in [0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x85, 0x200b, 0x2028, 0x2029, 0xfeff] {
        let c = char::from_u32(kept).unwrap();
        for function in ["trim", "ltrim", "rtrim"] {
            assert_eq!(
                text(&format!("SELECT {function}(chr({kept}) || 'a' || chr({kept}))")),
                format!("{c}a{c}"),
                "{function} U+{kept:04X}"
            );
        }
    }
    assert_eq!(text("SELECT trim(' ' || chr(9) || ' a ' || chr(10) || ' ')"), "\t a \n");
}

#[test]
fn reverse_takes_ascii_by_character_and_other_text_by_cluster() {
    assert_eq!(text("SELECT reverse('a' || chr(13) || chr(10) || 'b')"), "b\n\ra");
    assert_eq!(text("SELECT reverse('é' || chr(13) || chr(10) || 'b')"), "b\r\né");
    assert_eq!(text("SELECT reverse('e' || chr(769) || 'a')"), "ae\u{301}");
}

fn rows(sql: &str) -> Vec<Vec<String>> {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let result = connection.query(sql).unwrap();
    let text = |value: &pintaildb::Value| match value.is_null() {
        true => "NULL".into(),
        false => value.try_to_string().unwrap(),
    };
    (0..result.collection.len())
        .map(|row| result.collection.row(row).unwrap().iter().map(text).collect())
        .collect()
}

fn error(sql: &str) -> String {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    match connection.query(sql) {
        Ok(_) => panic!("no error: {sql}"),
        Err(error) => error.to_string(),
    }
}

/// A text, and what `upper`, `lower`, `reverse`, `trim`, `ltrim` and `rtrim` make of it.
const TEXTS: [[&str; 7]; 14] = [
    ["", "", "", "", "", "", ""],
    [
        "Hello World",
        "HELLO WORLD",
        "hello world",
        "dlroW olleH",
        "Hello World",
        "Hello World",
        "Hello World",
    ],
    [
        "Twelve Bytes",
        "TWELVE BYTES",
        "twelve bytes",
        "setyB evlewT",
        "Twelve Bytes",
        "Twelve Bytes",
        "Twelve Bytes",
    ],
    [
        "Thirteen Byte",
        "THIRTEEN BYTE",
        "thirteen byte",
        "etyB neetrihT",
        "Thirteen Byte",
        "Thirteen Byte",
        "Thirteen Byte",
    ],
    [
        "straße ŉ ǰ",
        "STRAẞE ŉ ǰ",
        "straße ŉ ǰ",
        "ǰ ŉ eßarts",
        "straße ŉ ǰ",
        "straße ŉ ǰ",
        "straße ŉ ǰ",
    ],
    [
        "ﬁ İstanbul ıI",
        "ﬁ İSTANBUL II",
        "ﬁ istanbul ıi",
        "Iı lubnatsİ ﬁ",
        "ﬁ İstanbul ıI",
        "ﬁ İstanbul ıI",
        "ﬁ İstanbul ıI",
    ],
    ["ΑΣ ΣΑΣ", "ΑΣ ΣΑΣ", "ασ σασ", "ΣΑΣ ΣΑ", "ΑΣ ΣΑΣ", "ΑΣ ΣΑΣ", "ΑΣ ΣΑΣ"],
    [
        "ⱥȺ ɐ Ɐ ẞ Ω K ǆ",
        "ȺȺ Ɐ Ɐ ẞ Ω K Ǆ",
        "ⱥⱥ ɐ ɐ ß ω k ǆ",
        "ǆ K Ω ẞ Ɐ ɐ Ⱥⱥ",
        "ⱥȺ ɐ Ɐ ẞ Ω K ǆ",
        "ⱥȺ ɐ Ɐ ẞ Ω K ǆ",
        "ⱥȺ ɐ Ɐ ẞ Ω K ǆ",
    ],
    ["ᾀ ᾳ ῃ", "ᾈ ᾼ ῌ", "ᾀ ᾳ ῃ", "ῃ ᾳ ᾀ", "ᾀ ᾳ ῃ", "ᾀ ᾳ ῃ", "ᾀ ᾳ ῃ"],
    [
        "  Both Ends ",
        "  BOTH ENDS ",
        "  both ends ",
        " sdnE htoB  ",
        "Both Ends",
        "Both Ends ",
        "  Both Ends",
    ],
    [
        "\u{a0} É ",
        "\u{a0} É ",
        "\u{a0} é ",
        " É \u{a0}",
        "É",
        "É ",
        "\u{a0} É",
    ],
    [
        "e\u{301}a🇩🇪🇫🇷",
        "E\u{301}A🇩🇪🇫🇷",
        "e\u{301}a🇩🇪🇫🇷",
        "🇫🇷🇩🇪ae\u{301}",
        "e\u{301}a🇩🇪🇫🇷",
        "e\u{301}a🇩🇪🇫🇷",
        "e\u{301}a🇩🇪🇫🇷",
    ],
    ["   ", "   ", "   ", "   ", "", "", ""],
    ["a\r\nb", "A\r\nB", "a\r\nb", "b\n\ra", "a\r\nb", "a\r\nb", "a\r\nb"],
];
const FUNCTIONS: &str = "upper(s), lower(s), reverse(s), trim(s), ltrim(s), rtrim(s)";

#[test]
fn texts_as_constants() {
    for expected in TEXTS {
        let sql = FUNCTIONS.replace("(s)", &format!("('{}')", expected[0]));
        assert_eq!(rows(&format!("SELECT {sql}")), [&expected[1..]]);
    }
    let sql = FUNCTIONS.replace("(s)", "(NULL)");
    assert_eq!(rows(&format!("SELECT {sql}")), [["NULL"; 6]]);
}

/// ASCII and other texts, NULLs, and short and long ones side by side in every vector, all rows and some of them.
#[test]
fn texts_in_mixed_vectors() {
    let values: Vec<String> = TEXTS.iter().map(|row| format!("('{}')", row[0])).collect();
    let table = format!(
        "CREATE TABLE t AS SELECT i, s FROM range(500) r(i), (VALUES {}, (NULL)) v(s);",
        values.join(", ")
    );
    for (filter, count) in [("true", "500"), ("i % 5 = 0", "100")] {
        let found = rows(&format!(
            "{table} SELECT s, {FUNCTIONS}, count(*) FROM t WHERE {filter} GROUP BY ALL"
        ));
        assert_eq!(found.len(), TEXTS.len() + 1);
        for expected in TEXTS.iter().chain([&["NULL"; 7]]) {
            let mut expected = expected.to_vec();
            expected.push(count);
            assert!(found.iter().any(|row| *row == expected), "{expected:?} in {found:?}");
        }
    }
}

#[test]
fn long_texts() {
    assert_eq!(
        rows(
            "SELECT upper(s) = repeat('AB', 50000), lower(s) = repeat('ab', 50000), reverse(s) = repeat('bA', 50000), \
             trim('  ' || s || ' ') = s, upper(s || 'é') = repeat('AB', 50000) || 'É', \
             reverse(s || 'é') = 'é' || repeat('bA', 50000), decode(encode(s)) = s, unhex(hex(s)) = encode(s), \
             from_base64(to_base64(encode(s))) = encode(s) \
             FROM (SELECT repeat('Ab', 50000 + i - i) AS s FROM range(3) r(i))"
        ),
        [["true"; 9]; 3]
    );
}

#[test]
fn hex_of_integers() {
    let found = rows(
        "SELECT hex(x::BIGINT), hex(x::HUGEINT) \
         FROM (VALUES (0), (1), (15), (16), (255), (-1), (281474976710656), (9223372036854775807), \
               (-9223372036854775808), (NULL)) v(x)",
    );
    let expected = [
        ["0", "0"],
        ["1", "1"],
        ["F", "F"],
        ["10", "10"],
        ["FF", "FF"],
        ["FFFFFFFFFFFFFFFF", "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"],
        ["1000000000000", "1000000000000"],
        ["7FFFFFFFFFFFFFFF", "7FFFFFFFFFFFFFFF"],
        ["8000000000000000", "FFFFFFFFFFFFFFFF8000000000000000"],
        ["NULL", "NULL"],
    ];
    assert_eq!(found, expected);
    assert_eq!(
        rows(
            "SELECT hex(18446744073709551615::UBIGINT), hex(340282366920938463463374607431768211455::UHUGEINT), \
             hex((-170141183460469231731687303715884105728)::HUGEINT)"
        ),
        [[
            "FFFFFFFFFFFFFFFF",
            "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            "80000000000000000000000000000000"
        ]]
    );
}

#[test]
fn decoded_texts() {
    assert_eq!(
        rows(
            "SELECT from_base64(''), from_base64('QQ=='), from_base64('QUI='), from_base64('QUJDREVG'), from_base64(NULL)"
        ),
        [["", "A", "AB", "ABCDEF", "NULL"]]
    );
    assert_eq!(
        rows(
            "SELECT unhex(''), unhex('4a4B'), unhex('aBc'), unhex(NULL), decode('\\xC3\\xA9'::BLOB), decode(NULL::BLOB)"
        ),
        [["", "JK", "\\x0A\\xBC", "NULL", "é", "NULL"]]
    );
    for (text, reason) in [
        ("QUI=QUI=", "invalid byte value '61' at position 3"),
        ("QUI=QUJD", "invalid byte value '61' at position 3"),
        ("QU=D", "data after the padding at position 3"),
        ("QUJDR===", "invalid byte value '61' at position 5"),
        ("====", "invalid byte value '61' at position 0"),
        ("QUéD", "length must be a multiple of 4"),
    ] {
        let expected = format!("Could not decode string \"{text}\" as base64: {reason}");
        let found = error(&format!("SELECT from_base64('{text}')"));
        assert!(found.contains(&expected), "{found}");
    }
    for (text, digit) in [("4z", 'z'), ("4é", 'é'), ("é4", 'é'), ("xyz", 'x')] {
        let found = error(&format!("SELECT unhex('{text}')"));
        assert!(
            found.contains(&format!("Invalid input for hex digit: {digit}")),
            "{found}"
        );
    }
    assert!(error("SELECT decode('\\xFF'::BLOB)").contains("could not convert blob to UTF8 string"));
}
