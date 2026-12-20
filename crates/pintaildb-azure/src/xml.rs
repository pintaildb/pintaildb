// The XML of Blob Storage's "List Blobs" (`EnumerationResults`) and of its errors (`<Error>`), as the Azure SDK's
// generated `rest_client.cpp` reads them @ rust-port-baseline
//
//! A blob listing's names, sizes, times and ETags, the directories in it, and its next marker; an error's code and message.

use quick_xml::Reader;
use quick_xml::events::Event;

/// A blob of a listing (`BlobItem`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListedBlob {
    pub name: String,
    pub size: u64,
    /// `Last-Modified`, an HTTP date
    pub last_modified: String,
    pub etag: String,
}

/// A page of a listing (`ListBlobsPagedResponse`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub blobs: Vec<ListedBlob>,
    /// `BlobPrefix`: the names up to the delimiter, with it
    pub prefixes: Vec<String>,
    /// `NextMarker`: empty on the last page
    pub next_marker: String,
}

/// The text of each element, with the names of the elements it is in (`Blobs/Blob/Name`, ...).
fn walk(xml: &str, mut visit: impl FnMut(&[String], &str), mut on_end: impl FnMut(&[String])) -> Option<()> {
    let mut reader = Reader::from_str(xml);
    let mut path: Vec<String> = Vec::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(start) => {
                path.push(String::from_utf8_lossy(start.local_name().as_ref()).into_owned());
            }
            Event::End(_) => {
                on_end(&path);
                path.pop();
            }
            Event::Text(text) => {
                let text = text.xml_content().ok()?;
                visit(&path, &text);
            }
            Event::CData(text) => visit(&path, &String::from_utf8_lossy(&text)),
            // `&amp;`, `&#38;`: quick-xml gives entities apart from the text around them
            Event::GeneralRef(entity) => {
                let text = match entity.resolve_char_ref().ok()? {
                    Some(c) => c.to_string(),
                    None => match entity.as_ref() {
                        b"amp" => "&".to_string(),
                        b"lt" => "<".to_string(),
                        b"gt" => ">".to_string(),
                        b"quot" => "\"".to_string(),
                        b"apos" => "'".to_string(),
                        _ => return None,
                    },
                };
                visit(&path, &text);
            }
            Event::Eof => return Some(()),
            _ => {}
        }
    }
}

/// `ListBlobsFlatSegmentResponse`, or `None` for a body that is not one.
pub fn parse_listing(xml: &str) -> Option<Listing> {
    let state = std::cell::RefCell::new((Listing::default(), ListedBlob::default()));
    walk(
        xml,
        |path, text| {
            let (listing, blob) = &mut *state.borrow_mut();
            let names: Vec<&str> = path.iter().map(String::as_str).collect();
            match names.as_slice() {
                ["EnumerationResults", "NextMarker"] => listing.next_marker += text,
                ["EnumerationResults", "Blobs", "Blob" | "BlobPrefix", "Name"] => blob.name += text,
                ["EnumerationResults", "Blobs", "Blob", "Properties", "Content-Length"] => {
                    blob.size = text.trim().parse().unwrap_or(0);
                }
                ["EnumerationResults", "Blobs", "Blob", "Properties", "Last-Modified"] => blob.last_modified += text,
                ["EnumerationResults", "Blobs", "Blob", "Properties", "Etag"] => blob.etag += text,
                _ => {}
            }
        },
        |path| {
            if path.len() == 3 && path[2] == "Blob" {
                let (listing, blob) = &mut *state.borrow_mut();
                listing.blobs.push(std::mem::take(blob));
            }
            if path.len() == 3 && path[2] == "BlobPrefix" {
                let (listing, blob) = &mut *state.borrow_mut();
                listing.prefixes.push(std::mem::take(blob).name);
            }
        },
    )?;
    Some(state.into_inner().0)
}

/// `<Error><Code>...</Code><Message>...</Message></Error>`: its code and message, empty where it has none.
pub fn parse_error(xml: &str) -> (String, String) {
    let (mut code, mut message) = (String::new(), String::new());
    walk(
        xml,
        |path, text| match path {
            [error, name] if error == "Error" && name == "Code" => code += text,
            [error, name] if error == "Error" && name == "Message" => message += text,
            _ => {}
        },
        |_| {},
    );
    (code, message)
}

/// The block list of `Put Block List` (`CommitBlockList`).
pub fn block_list(ids: &[String]) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
    for id in ids {
        xml += &format!("<Latest>{id}</Latest>");
    }
    xml + "</BlockList>"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_listing_and_an_error() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="http://127.0.0.1:28000/devstoreaccount1" ContainerName="c">
  <Prefix>a/</Prefix><Blobs>
    <Blob><Name>a/x &amp; y.csv</Name><Properties><Last-Modified>Tue, 08 Dec 2026 09:50:52 GMT</Last-Modified>
      <Etag>0x8DE1</Etag><Content-Length>42</Content-Length></Properties></Blob>
    <Blob><Name>a/z.parquet</Name><Properties><Content-Length>7</Content-Length><Etag>"0x8DE2"</Etag></Properties></Blob>
    <BlobPrefix><Name>a/b &amp; c/</Name></BlobPrefix>
  </Blobs><NextMarker>m2</NextMarker></EnumerationResults>"#;
        let listing = parse_listing(xml).unwrap();
        assert_eq!(listing.next_marker, "m2");
        assert_eq!(listing.blobs.len(), 2);
        assert_eq!(listing.prefixes, ["a/b & c/"]);
        assert_eq!(listing.blobs[0].name, "a/x & y.csv");
        assert_eq!(listing.blobs[0].size, 42);
        assert_eq!(listing.blobs[0].last_modified, "Tue, 08 Dec 2026 09:50:52 GMT");
        assert_eq!(listing.blobs[1].etag, "\"0x8DE2\"");
        let error = "<?xml version=\"1.0\"?><Error><Code>ContainerNotFound</Code><Message>The specified container \
                     does not exist.\nRequestId:1</Message></Error>";
        let (code, message) = parse_error(error);
        assert_eq!(code, "ContainerNotFound");
        assert!(message.starts_with("The specified container does not exist."));
        assert_eq!(
            block_list(&["AAAAAA==".into()]),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList><Latest>AAAAAA==</Latest></BlockList>"
        );
    }
}
