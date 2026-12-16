// Ported from pintaildb-excel src/excel/include/xlsx/xml_parser.hpp (XMLParser) @ 253b166. The extension drives expat
// with callbacks and suspends it when a chunk is full; here quick-xml is pulled one event at a time, so a reader
// that has what it needs simply stops pulling.

use std::borrow::Cow;
use std::io::{BufRead, BufReader};

use pintaildb_common::{Error, ErrorKind, Result};
use quick_xml::events::{BytesEnd, BytesStart, Event};

use crate::zip::EntryReader;

/// An event of the document, with entity and character references resolved in text. It borrows from the reader's
/// buffer: a sheet has several events for each cell, so none of them is copied.
pub enum XmlEvent<'a> {
    /// an element starts (an empty element is a start and an end)
    Start(BytesStart<'a>),
    /// an element ends: its name, with its prefix
    End(BytesEnd<'a>),
    /// character data (none, for what a reader has no use for)
    Text(Cow<'a, [u8]>),
    /// the document ended
    Eof,
}

/// `XMLParser`: a document read as a stream of events.
pub struct XmlReader {
    reader: quick_xml::Reader<BufReader<EntryReader>>,
    buf: Vec<u8>,
    /// the last event was the start of an empty element, whose end comes next without any bytes of its own
    in_empty: bool,
}

fn parse_error(position: u64, error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, format!("XML parse error at byte {position}: {error}"))
}

impl XmlReader {
    pub fn new(entry: EntryReader) -> Self {
        let mut reader = quick_xml::Reader::from_reader(BufReader::with_capacity(1 << 16, entry));
        let config = reader.config_mut();
        config.expand_empty_elements = true;
        config.trim_text(false);
        Self {
            reader,
            buf: Vec::with_capacity(1024),
            in_empty: false,
        }
    }

    /// The bytes after the last event that are read already, for a caller that knows them without the parser; none
    /// inside an empty element. They start where the parser is after an element's start or end.
    pub fn buffered(&self) -> &[u8] {
        if self.in_empty {
            return &[];
        }
        self.reader.get_ref().buffer()
    }

    /// Passes over `count` of the [`Self::buffered`] bytes: whole elements, as the parser keeps those that are open.
    pub fn skip(&mut self, count: usize) {
        self.reader.stream().consume(count);
    }

    /// The next event: an element or text. Comments, declarations and processing instructions are empty text.
    pub fn next(&mut self) -> Result<XmlEvent<'_>> {
        self.buf.clear();
        let before = self.reader.buffer_position();
        let event = match self.reader.read_event_into(&mut self.buf) {
            Ok(event) => event,
            Err(error) => return Err(parse_error(self.reader.error_position(), error)),
        };
        let position = self.reader.buffer_position();
        // `<` and `>` are not in the event, nor is the `/` of an empty element
        self.in_empty = matches!(&event, Event::Start(start) if position - before != start.len() as u64 + 2);
        Ok(match event {
            Event::Start(start) => XmlEvent::Start(start),
            Event::End(end) => XmlEvent::End(end),
            Event::Text(text) => XmlEvent::Text(match text.xml_content().map_err(|e| parse_error(position, e))? {
                Cow::Borrowed(s) => Cow::Borrowed(s.as_bytes()),
                Cow::Owned(s) => Cow::Owned(s.into_bytes()),
            }),
            Event::CData(data) => XmlEvent::Text(data.into_inner()),
            Event::GeneralRef(reference) => {
                if reference.is_char_ref() {
                    let c = reference
                        .resolve_char_ref()
                        .map_err(|e| parse_error(position, e))?
                        .ok_or_else(|| parse_error(position, "a character reference to no character"))?;
                    XmlEvent::Text(Cow::Owned(c.to_string().into_bytes()))
                } else {
                    let name = reference.decode().map_err(|e| parse_error(position, e))?;
                    match quick_xml::escape::resolve_predefined_entity(&name) {
                        Some(resolved) => XmlEvent::Text(Cow::Borrowed(resolved.as_bytes())),
                        None => return Err(parse_error(position, format!("undefined entity &{name};"))),
                    }
                }
            }
            Event::Eof => XmlEvent::Eof,
            Event::Empty(_) | Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {
                XmlEvent::Text(Cow::Borrowed(&[]))
            }
        })
    }
}

/// `MatchTag`: whether the element `name` is `tag`, whatever its namespace prefix.
pub fn match_tag(tag: &[u8], name: &[u8]) -> bool {
    let local = match name.iter().position(|&c| c == b':') {
        Some(colon) => &name[colon + 1..],
        None => name,
    };
    local == tag
}

/// The value of the attribute `key` (as written, with its prefix) of `start`, unescaped.
pub fn attribute(start: &BytesStart<'_>, key: &[u8]) -> Result<Option<String>> {
    for attr in start.attributes().with_checks(false) {
        let attr = attr.map_err(|e| parse_error(0, e))?;
        if attr.key.as_ref() == key {
            let value = attr.unescape_value().map_err(|e| parse_error(0, e))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}
