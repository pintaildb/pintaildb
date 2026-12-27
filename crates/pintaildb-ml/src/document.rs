//! Reads JSON, and UBJSON, its binary form, as far as model files need them. Numbers in a row become one list of DOUBLEs, as a
//! model has millions of them. The files may come from anyone: nothing here trusts a length or a nesting in them.

use pintaildb_common::json::{self, Json};
use pintaildb_common::{Error, Result};

use crate::rows::invalid;

/// How deep arrays and objects may be nested; model files need about 7.
const MOST_NESTED: usize = 64;

/// A value of a document.
#[derive(Debug, PartialEq)]
pub enum Node {
    Null,
    Number(f64),
    Text(String),
    /// an array of numbers or BOOLEANs, or an empty one
    Numbers(Vec<f64>),
    List(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    /// The field `name` of an object.
    pub fn get(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Object(fields) => fields.iter().find(|(have, _)| have == name).map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The number, which model files often write as a text.
    pub fn number(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(text) => text.parse().ok(),
            _ => None,
        }
    }

    pub fn numbers(&self) -> Option<&[f64]> {
        match self {
            Self::Numbers(values) => Some(values),
            _ => None,
        }
    }

    pub fn list(&self) -> Option<&[Self]> {
        match self {
            Self::List(values) => Some(values),
            Self::Numbers(values) if values.is_empty() => Some(&[]),
            _ => None,
        }
    }
}

/// The document in `bytes`, JSON or UBJSON. The fields of objects that are named in `skipped` are read as NULL.
pub fn read(bytes: &[u8], skipped: &[&str]) -> Result<Node> {
    let mut reader = Reader { bytes, at: 0, skipped };
    // (in JSON an object goes on with a name in quotes or ends, in UBJSON with the type of the name's length)
    let json = bytes.first() == Some(&b'{') && {
        let next = bytes[1..].iter().find(|byte| !byte.is_ascii_whitespace());
        matches!(next, Some(b'"' | b'}'))
    };
    let document = match json {
        true => reader.json(0)?,
        false => reader.binary(0)?,
    };
    if reader.bytes[reader.at..].iter().any(|byte| !byte.is_ascii_whitespace()) {
        return Err(reader.error("there is more after its end"));
    }
    Ok(document)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    skipped: &'a [&'a str],
}

/// An array as it grows: of numbers as long as it has no other values.
#[derive(Default)]
struct Array {
    numbers: Vec<f64>,
    others: Vec<Node>,
}

impl Array {
    fn push(&mut self, value: Node) {
        match value {
            Node::Number(value) if self.others.is_empty() => self.numbers.push(value),
            value => {
                self.others.extend(self.numbers.drain(..).map(Node::Number));
                self.others.push(value);
            }
        }
    }

    fn finish(self) -> Node {
        match self.others.is_empty() {
            true => Node::Numbers(self.numbers),
            false => Node::List(self.others),
        }
    }
}

impl Reader<'_> {
    fn error(&self, what: &str) -> Error {
        invalid(format!(
            "import_model: the file is damaged or not a model: {what}, at byte {}",
            self.at
        ))
    }

    fn nested(&self, depth: usize) -> Result<usize> {
        match depth < MOST_NESTED {
            true => Ok(depth + 1),
            false => Err(self.error("it is nested too deeply")),
        }
    }

    fn field(&self, name: String, value: Node) -> (String, Node) {
        let skipped = self.skipped.contains(&name.as_str());
        (name, if skipped { Node::Null } else { value })
    }

    fn peek(&self) -> Result<u8> {
        let byte = self.bytes.get(self.at).copied();
        byte.ok_or_else(|| self.error("it ends too early"))
    }

    // JSON

    /// The next byte that isn't space, which stays the next one.
    fn after_space(&mut self) -> Result<u8> {
        while self.peek()?.is_ascii_whitespace() {
            self.at += 1;
        }
        self.peek()
    }

    fn expect(&mut self, byte: u8) -> Result<()> {
        if self.after_space()? != byte {
            return Err(self.error(&format!("there is no '{}'", char::from(byte))));
        }
        self.at += 1;
        Ok(())
    }

    /// Whether an array or object that ends with `end` goes on, after its first value if not `first`.
    fn goes_on(&mut self, end: u8, first: bool) -> Result<bool> {
        if self.after_space()? == end {
            self.at += 1;
            return Ok(false);
        }
        if !first {
            self.expect(b',')?;
        }
        Ok(true)
    }

    fn json_text(&mut self) -> Result<String> {
        if self.after_space()? != b'"' {
            return Err(self.error("there is no text in quotes"));
        }
        match json::parse_prefix(self.bytes, self.at) {
            Ok((Json::Str(ref mut text), end)) => {
                self.at = end;
                Ok(std::mem::take(text))
            }
            _ => Err(self.error("a text can't be read")),
        }
    }

    fn json(&mut self, depth: usize) -> Result<Node> {
        match self.after_space()? {
            b'{' => {
                let depth = self.nested(depth)?;
                self.at += 1;
                let mut fields = Vec::new();
                while self.goes_on(b'}', fields.is_empty())? {
                    let name = self.json_text()?;
                    self.expect(b':')?;
                    let value = self.json(depth)?;
                    fields.push(self.field(name, value));
                }
                Ok(Node::Object(fields))
            }
            b'[' => {
                let depth = self.nested(depth)?;
                self.at += 1;
                let mut array = Array::default();
                let mut first = true;
                while self.goes_on(b']', first)? {
                    first = false;
                    array.push(self.json(depth)?);
                }
                Ok(array.finish())
            }
            b'"' => self.json_text().map(Node::Text),
            _ => {
                let rest = &self.bytes[self.at..];
                let word = |byte: &u8| byte.is_ascii_alphanumeric() || b"+-.".contains(byte);
                let length = rest.iter().take_while(|byte| word(byte)).count();
                let text = std::str::from_utf8(&rest[..length]).unwrap_or_default();
                let value = match text {
                    "null" => Node::Null,
                    "true" => Node::Number(1.0),
                    "false" => Node::Number(0.0),
                    _ => Node::Number(text.parse().map_err(|_| self.error("a value can't be read"))?),
                };
                self.at += length;
                Ok(value)
            }
        }
    }

    // UBJSON

    fn take(&mut self, count: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(count).filter(|end| *end <= self.bytes.len());
        let end = end.ok_or_else(|| self.error("it ends too early"))?;
        let from = std::mem::replace(&mut self.at, end);
        Ok(&self.bytes[from..end])
    }

    /// The bytes of a number of type `ty`.
    fn size(&self, ty: u8) -> Result<usize> {
        match ty {
            b'i' | b'U' => Ok(1),
            b'I' => Ok(2),
            b'l' | b'd' => Ok(4),
            b'L' | b'D' => Ok(8),
            _ => Err(self.error("a value has an unknown type")),
        }
    }

    fn number(&mut self, ty: u8) -> Result<f64> {
        let size = self.size(ty)?;
        Ok(number(ty, self.take(size)?))
    }

    /// A length, after its type.
    fn length(&mut self) -> Result<usize> {
        let ty = self.take(1)?[0];
        let length = match ty {
            b'd' | b'D' => -1.0,
            _ => self.number(ty)?,
        };
        // (no file is that long)
        match (0.0..1e15).contains(&length) {
            true => Ok(length as usize),
            false => Err(self.error("a length can't be right")),
        }
    }

    fn binary_text(&mut self) -> Result<String> {
        let length = self.length()?;
        let text = self.take(length)?.to_vec();
        String::from_utf8(text).map_err(|_| self.error("a text is not UTF-8"))
    }

    fn binary(&mut self, depth: usize) -> Result<Node> {
        let ty = self.take(1)?[0];
        match ty {
            b'Z' => Ok(Node::Null),
            b'T' => Ok(Node::Number(1.0)),
            b'F' => Ok(Node::Number(0.0)),
            b'S' => self.binary_text().map(Node::Text),
            b'{' => {
                let depth = self.nested(depth)?;
                let mut fields = Vec::new();
                while self.peek()? != b'}' {
                    let name = self.binary_text()?;
                    let value = self.binary(depth)?;
                    fields.push(self.field(name, value));
                }
                self.at += 1;
                Ok(Node::Object(fields))
            }
            b'[' => self.binary_array(depth),
            _ => self.number(ty).map(Node::Number),
        }
    }

    fn binary_array(&mut self, depth: usize) -> Result<Node> {
        let depth = self.nested(depth)?;
        if self.peek()? == b'$' {
            // numbers of one type, one after another
            self.at += 1;
            let ty = self.take(1)?[0];
            let size = self.size(ty)?;
            if self.take(1)? != b"#" {
                return Err(self.error("an array has a type and no length"));
            }
            let bytes = self.length()?.checked_mul(size);
            let bytes = bytes.ok_or_else(|| self.error("a length can't be right"))?;
            let values = self.take(bytes)?.chunks_exact(size);
            return Ok(Node::Numbers(values.map(|bytes| number(ty, bytes)).collect()));
        }
        let mut array = Array::default();
        if self.peek()? == b'#' {
            self.at += 1;
            // (each takes a byte at least, so a wrong length ends with the file)
            for _ in 0..self.length()? {
                array.push(self.binary(depth)?);
            }
            return Ok(array.finish());
        }
        while self.peek()? != b']' {
            array.push(self.binary(depth)?);
        }
        self.at += 1;
        Ok(array.finish())
    }
}

/// The number of type `ty` in `bytes`, as many as the type has, the highest first.
fn number(ty: u8, bytes: &[u8]) -> f64 {
    let bits = bytes.iter().fold(0u64, |bits, byte| bits << 8 | u64::from(*byte));
    match ty {
        b'i' => f64::from(bits as u8 as i8),
        b'I' => f64::from(bits as u16 as i16),
        b'l' => f64::from(bits as u32 as i32),
        b'L' => bits as i64 as f64,
        b'd' => f64::from(f32::from_bits(bits as u32)),
        b'D' => f64::from_bits(bits),
        _ => bits as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(fields: Vec<(&str, Node)>) -> Node {
        Node::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
        )
    }

    #[test]
    fn json_and_ubjson_give_the_same() {
        let json =
            br#"{ "a" : [1, -2.5e0, true], "b\n": "x\"y", "c": [], "d": [1, "z", {}], "gone": [1, 2], "e": null } "#;
        let mut binary = b"{i\x01a[i\x01d".to_vec();
        binary.extend((-2.5f32).to_be_bytes());
        binary.extend(b"T]U\x02b\nSi\x03x\"yi\x01c[]i\x01d[#i\x03I\x00\x01Si\x01z{}i\x04gone[$l#L\0\0\0\0\0\0\0\x02\0\0\0\x01\0\0\0\x02i\x01eZ}");
        let expected = || {
            object(vec![
                ("a", Node::Numbers(vec![1.0, -2.5, 1.0])),
                ("b\n", Node::Text("x\"y".to_string())),
                ("c", Node::Numbers(vec![])),
                (
                    "d",
                    Node::List(vec![Node::Number(1.0), Node::Text("z".to_string()), object(vec![])]),
                ),
                ("gone", Node::Null),
                ("e", Node::Null),
            ])
        };
        assert_eq!(read(json, &["gone"]).unwrap(), expected());
        assert_eq!(read(&binary, &["gone"]).unwrap(), expected());
        // cut anywhere, neither is a document
        for length in 0..binary.len() {
            assert!(read(&binary[..length], &[]).is_err(), "{length}");
        }
        for length in 0..json.len() - 2 {
            assert!(read(&json[..length], &[]).is_err(), "{length}");
        }
    }

    #[test]
    fn numbers_of_all_types() {
        let mut bytes = b"[i\xffU\xffI\xff\xfel\xff\xff\xff\xfdL\xff\xff\xff\xff\xff\xff\xff\xfcD".to_vec();
        bytes.extend(0.1f64.to_be_bytes());
        bytes.push(b']');
        let expected = Node::Numbers(vec![-1.0, 255.0, -2.0, -3.0, -4.0, 0.1]);
        assert_eq!(read(&bytes, &[]).unwrap(), expected);
    }

    #[test]
    fn what_is_wrong_is_an_error() {
        let deep = |open: &[u8]| open.repeat(1_000_000);
        for bytes in [
            deep(b"["),
            deep(b"{\"a\":"),
            deep(b"{i\x01a"),
            b"[$d#L\x7f\xff\xff\xff\xff\xff\xff\xff".to_vec(),
            b"[$D#L\x00\x00\x00\x00\x7f\xff\xff\xff1234".to_vec(),
            b"[$T#L\x00\x00\x00\x00\x7f\xff\xff\xff".to_vec(),
            b"[#L\x00\x00\x00\x00\x7f\xff\xff\xff".to_vec(),
            b"Si\xff".to_vec(),
            b"Si\x01\xff".to_vec(),
            b"{} x".to_vec(),
            b"{\"a\" 1}".to_vec(),
            b"{\"a\": 1 \"b\": 2}".to_vec(),
            b"{\"a\": what}".to_vec(),
        ] {
            assert!(read(&bytes, &[]).is_err(), "{:?}", &bytes[..bytes.len().min(20)]);
        }
    }
}
