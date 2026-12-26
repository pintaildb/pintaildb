//! `trim` and `reverse` where what counts as a space or a character matters. The expected text comes from the C++
//! baseline v2.0.1.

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
