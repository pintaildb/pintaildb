// Ported from cpp-baseline-httpfs/src/s3/s3_xml_response.cpp (`S3XMLResponseParser`), at the commit ../cpp-baseline pins
// (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! The XML S3 answers with: an `<Error>` (its code, message, access key and region) and a `ListBucketResult`
//! (`ListObjectsV2`). A small reader of elements and text, enough for those: names are compared without their
//! namespace prefix, and anything that is not well formed is no answer at all, as in C++.

/// An element: its local name, the elements in it and its text.
#[derive(Debug, Default)]
struct Node {
    name: String,
    children: Vec<Node>,
    text: String,
}

impl Node {
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    fn child_text(&self, name: &str) -> Option<String> {
        self.child(name).map(|child| child.text.clone())
    }
}

/// The text with its entities replaced, or `None` for one that is not XML's.
fn unescape(text: &str) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        result += &rest[..at];
        let end = rest[at..].find(';')? + at;
        let entity = &rest[at + 1..end];
        match entity {
            "amp" => result.push('&'),
            "lt" => result.push('<'),
            "gt" => result.push('>'),
            "quot" => result.push('"'),
            "apos" => result.push('\''),
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    entity.strip_prefix('#')?.parse().ok()?
                };
                result.push(char::from_u32(code)?);
            }
        }
        rest = &rest[end + 1..];
    }
    result += rest;
    Some(result)
}

fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// The root element of `input`, or `None` if it is not well formed.
fn parse(input: &str) -> Option<Node> {
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;
    let mut rest = input.trim_start_matches('\u{feff}');
    loop {
        let Some(at) = rest.find('<') else {
            if !rest.trim().is_empty() && !stack.is_empty() {
                return None;
            }
            break;
        };
        let text = &rest[..at];
        if let Some(top) = stack.last_mut() {
            top.text += &unescape(text)?;
        } else if !text.trim().is_empty() {
            return None;
        }
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("<?") {
            rest = &after[after.find("?>")? + 2..];
        } else if let Some(after) = rest.strip_prefix("<!--") {
            rest = &after[after.find("-->")? + 3..];
        } else if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after.find("]]>")?;
            stack.last_mut()?.text += &after[..end];
            rest = &after[end + 3..];
        } else if let Some(after) = rest.strip_prefix("<!") {
            rest = &after[after.find('>')? + 1..];
        } else if let Some(after) = rest.strip_prefix("</") {
            let end = after.find('>')?;
            let node = stack.pop()?;
            if local_name(after[..end].trim()) != node.name {
                return None;
            }
            rest = &after[end + 1..];
            match stack.last_mut() {
                Some(parent) => parent.children.push(node),
                None if root.is_none() => root = Some(node),
                None => return None,
            }
        } else {
            let end = rest.find('>')?;
            let tag = &rest[1..end];
            let empty = tag.ends_with('/');
            let tag = tag.trim_end_matches('/');
            let name = tag.split_whitespace().next()?;
            let node = Node {
                name: local_name(name).to_string(),
                ..Node::default()
            };
            rest = &rest[end + 1..];
            if root.is_some() {
                return None;
            }
            if empty {
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            } else {
                stack.push(node);
            }
        }
    }
    if !stack.is_empty() {
        return None;
    }
    root
}

/// `S3XMLError`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct S3Error {
    pub code: String,
    pub message: String,
    pub access_key_id: String,
    /// the bucket's region, as `AuthorizationHeaderMalformed` names it
    pub region: String,
}

/// `S3XMLResponseParser::TryParseError`.
pub fn parse_error(input: &str) -> Option<S3Error> {
    let root = parse(input)?;
    if root.name != "Error" {
        return None;
    }
    Some(S3Error {
        code: root.child_text("Code").unwrap_or_default(),
        message: root.child_text("Message").unwrap_or_default(),
        access_key_id: root.child_text("AWSAccessKeyId").unwrap_or_default(),
        region: root.child_text("Region").unwrap_or_default(),
    })
}

/// `S3RequestUtil::ParseError`: the code and message of an S3 error body, for an error message.
pub fn error_details(body: &str) -> String {
    let Some(error) = parse_error(body).filter(|error| !error.code.is_empty()) else {
        return String::new();
    };
    let mut result = format!("\n\n{}", error.code);
    if !error.message.is_empty() {
        result += &format!(": {}", error.message);
    }
    if error.code == "InvalidAccessKeyId" && !error.access_key_id.is_empty() {
        result += &format!("\nInvalid Access Key: \"{}\"", error.access_key_id);
    }
    result
}

/// An object of a listing (`S3ListObjectsV2Object`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedObject {
    /// URL-encoded (`encoding-type=url`)
    pub key: String,
    pub size: String,
    /// ISO 8601, as `2009-10-12T17:50:30.000Z`
    pub last_modified: String,
    pub etag: String,
}

/// `S3ListObjectsV2Result`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    pub objects: Vec<ListedObject>,
    pub common_prefixes: Vec<String>,
    pub continuation_token: String,
}

/// `S3XMLResponseParser::TryParseListObjectsV2`.
pub fn parse_listing(input: &str) -> Option<Listing> {
    let root = parse(input)?;
    if root.name != "ListBucketResult" {
        return None;
    }
    let mut result = Listing {
        continuation_token: root.child_text("NextContinuationToken").unwrap_or_default(),
        ..Listing::default()
    };
    for child in &root.children {
        match child.name.as_str() {
            "Contents" => {
                let key = child.child_text("Key").filter(|key| !key.is_empty())?;
                result.objects.push(ListedObject {
                    key,
                    size: child.child_text("Size").unwrap_or_default(),
                    last_modified: child.child_text("LastModified").unwrap_or_default(),
                    etag: child.child_text("ETag").unwrap_or_default(),
                });
            }
            "CommonPrefixes" => {
                if let Some(prefix) = child.child_text("Prefix").filter(|prefix| !prefix.is_empty()) {
                    result.common_prefixes.push(prefix);
                }
            }
            _ => {}
        }
    }
    Some(result)
}

/// A listing's `LastModified` (`2009-10-12T17:50:30.000Z`, which C++ casts to TIMESTAMP) in microseconds since 1970;
/// `None` for anything else.
pub fn parse_iso8601(text: &str) -> Option<i64> {
    let text = text.trim();
    let text = text.strip_suffix('Z').unwrap_or(text);
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.splitn(3, '-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut clock_parts = clock.splitn(3, ':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second: i64 = clock_parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let micros: i64 = format!("{fraction:0<6}").get(..6)?.parse().ok()?;
    // days from 1970-01-01 of the proleptic Gregorian date (Howard Hinnant's `days_from_civil`)
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000_000 + second * 1_000_000 + micros)
}

/// What a multipart upload's start or end answered (`S3XMLResponse` of `S3XMLResponseParser::TryParse`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadResponse {
    /// `InitiateMultipartUploadResult` with its `UploadId`
    Initiated(String),
    /// `CompleteMultipartUploadResult` with an `ETag`
    Completed,
    /// an `<Error>`, which S3 may send with a 200 to a completion
    Error(S3Error),
    /// well formed, but none of those
    Unrecognized,
}

/// `S3XMLResponseParser::TryParse` of an upload's answer, or `None` if it is not well formed.
pub fn parse_upload_response(input: &str) -> Option<UploadResponse> {
    let root = parse(input)?;
    let found = |name: &str| root.child_text(name).filter(|text| !text.is_empty());
    Some(match root.name.as_str() {
        "InitiateMultipartUploadResult" => {
            found("UploadId").map_or(UploadResponse::Unrecognized, UploadResponse::Initiated)
        }
        "CompleteMultipartUploadResult" => {
            found("ETag").map_or(UploadResponse::Unrecognized, |_| UploadResponse::Completed)
        }
        "Error" => UploadResponse::Error(parse_error(input)?),
        _ => UploadResponse::Unrecognized,
    })
}

/// A key a bulk delete could not remove (`S3DeleteObjectsError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteError {
    pub key: String,
    pub code: String,
    pub message: String,
}

/// `S3XMLResponseParser::TryParseDeleteObjects`: the keys a `DeleteResult` names as not removed (with `Quiet`, the
/// removed ones are not named), or `None` if it is not one, or an `<Error>` in it lacks its key or code.
pub fn parse_delete_objects(input: &str) -> Option<Vec<DeleteError>> {
    let root = parse(input)?;
    if root.name != "DeleteResult" {
        return None;
    }
    let mut errors = Vec::new();
    for child in root.children.iter().filter(|child| child.name == "Error") {
        errors.push(DeleteError {
            key: child.child_text("Key").filter(|key| !key.is_empty())?,
            code: child.child_text("Code").filter(|code| !code.is_empty())?,
            message: child.child_text("Message").unwrap_or_default(),
        });
    }
    Some(errors)
}

/// `S3XMLWriter::WriteDeleteObjectsRequest`: the body of a bulk delete of `keys`, quiet.
pub fn delete_objects(keys: &[String]) -> String {
    let mut result =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">"
            .to_string();
    for key in keys {
        result += &format!("<Object><Key>{}</Key></Object>", escape(key));
    }
    result += "<Quiet>true</Quiet></Delete>";
    result
}

/// `S3XMLWriter::EscapeText`.
fn escape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => result += "&amp;",
            '<' => result += "&lt;",
            '>' => result += "&gt;",
            '\r' => result += "&#13;",
            c => result.push(c),
        }
    }
    result
}

/// `S3XMLWriter::WriteCompleteMultipartUploadRequest`: the parts, by their ETags in order.
pub fn complete_multipart_upload(etags: &[String]) -> String {
    let mut result = "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">".to_string();
    for (index, etag) in etags.iter().enumerate() {
        result += &format!(
            "<Part><ETag>{}</ETag><PartNumber>{}</PartNumber></Part>",
            escape(etag),
            index + 1
        );
    }
    result += "</CompleteMultipartUpload>";
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_deletes_are_written_and_read_as_cpp_s() {
        assert_eq!(
            delete_objects(&["a&b.csv".into(), "dir/c.csv".into()]),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Object><Key>a&amp;b.csv</Key></Object><Object><Key>dir/c.csv</Key></Object><Quiet>true</Quiet></Delete>"
        );
        assert_eq!(parse_delete_objects("<DeleteResult/>"), Some(vec![]));
        assert_eq!(
            parse_delete_objects(
                "<DeleteResult><Deleted><Key>x</Key></Deleted><Error><Key>k</Key><Code>AccessDenied</Code>\
                 </Error></DeleteResult>"
            ),
            Some(vec![DeleteError {
                key: "k".into(),
                code: "AccessDenied".into(),
                message: String::new()
            }])
        );
        // an error without its code, and another answer, are not a bulk delete's
        assert_eq!(
            parse_delete_objects("<DeleteResult><Error><Key>k</Key></Error></DeleteResult>"),
            None
        );
        assert_eq!(parse_delete_objects("<Error><Code>AccessDenied</Code></Error>"), None);
    }

    #[test]
    fn reads_and_writes_uploads() {
        let initiated = "<?xml version=\"1.0\"?><InitiateMultipartUploadResult xmlns=\"x\"><Bucket>b</Bucket>\
                         <Key>k</Key><UploadId>up&amp;1</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(
            parse_upload_response(initiated),
            Some(UploadResponse::Initiated("up&1".into()))
        );
        assert_eq!(
            parse_upload_response("<CompleteMultipartUploadResult><ETag>\"e\"</ETag></CompleteMultipartUploadResult>"),
            Some(UploadResponse::Completed)
        );
        assert_eq!(
            parse_upload_response("<InitiateMultipartUploadResult/>"),
            Some(UploadResponse::Unrecognized)
        );
        assert!(matches!(
            parse_upload_response("<Error><Code>InternalError</Code></Error>"),
            Some(UploadResponse::Error(error)) if error.code == "InternalError"
        ));
        assert_eq!(parse_upload_response("<Unclosed>"), None);
        assert_eq!(
            complete_multipart_upload(&["\"a&b\"".into(), "c".into()]),
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Part><ETag>\"a&amp;b\"</ETag>\
             <PartNumber>1</PartNumber></Part><Part><ETag>c</ETag><PartNumber>2</PartNumber></Part>\
             </CompleteMultipartUpload>"
        );
    }

    #[test]
    fn reads_errors() {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>InvalidAccessKeyId</Code>\
                    <Message>The key &amp; id</Message><AWSAccessKeyId>AKIA</AWSAccessKeyId>\
                    <RequestId>1</RequestId></Error>";
        assert_eq!(
            error_details(body),
            "\n\nInvalidAccessKeyId: The key & id\nInvalid Access Key: \"AKIA\""
        );
        let region = "<Error><Code>AuthorizationHeaderMalformed</Code><Region>eu-west-1</Region></Error>";
        assert_eq!(parse_error(region).unwrap().region, "eu-west-1");
        for bad in ["", "not xml", "<Error><Code>x</Error>", "<Error/><Error/>", "<Other/>"] {
            assert_eq!(parse_error(bad), None, "{bad}");
        }
        assert_eq!(error_details("<Error><Message>m</Message></Error>"), "");
    }

    #[test]
    fn reads_listings() {
        let body = "<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                    <Name>b</Name><IsTruncated>true</IsTruncated>\
                    <Contents><Key>a%2Fb.csv</Key><LastModified>2009-10-12T17:50:30.000Z</LastModified>\
                    <Size>10</Size><ETag>&quot;e&quot;</ETag></Contents>\
                    <Contents><Key>c.csv</Key><Size>0</Size></Contents>\
                    <CommonPrefixes><Prefix>dir/</Prefix></CommonPrefixes>\
                    <NextContinuationToken>tok/=</NextContinuationToken></ListBucketResult>";
        let listing = parse_listing(body).unwrap();
        assert_eq!(listing.objects.len(), 2);
        assert_eq!(
            (listing.objects[0].key.as_str(), listing.objects[0].size.as_str()),
            ("a%2Fb.csv", "10")
        );
        assert_eq!(listing.objects[0].etag, "\"e\"");
        assert_eq!(listing.objects[0].last_modified, "2009-10-12T17:50:30.000Z");
        assert_eq!(listing.objects[1].etag, "");
        assert_eq!(listing.common_prefixes, vec!["dir/"]);
        assert_eq!(listing.continuation_token, "tok/=");
        assert_eq!(
            parse_listing("<ListBucketResult><Contents><Size>1</Size></Contents></ListBucketResult>"),
            None
        );
        assert_eq!(parse_listing("<ListBucketResult/>").unwrap(), Listing::default());
    }

    #[test]
    fn reads_listing_times() {
        // 2009-10-12 17:50:30 UTC
        assert_eq!(parse_iso8601("2009-10-12T17:50:30.000Z"), Some(1_255_369_830_000_000));
        assert_eq!(parse_iso8601("2015-10-21T07:28:00Z"), Some(1_445_412_480_000_000));
        assert_eq!(parse_iso8601("2000-02-29T00:00:00.5Z"), Some(951_782_400_500_000));
        assert_eq!(parse_iso8601("1969-12-31T23:59:59.000Z"), Some(-1_000_000));
        for bad in [
            "",
            "2009-10-12",
            "2009-13-12T00:00:00Z",
            "2009-10-12T25:00:00Z",
            "x-10-12T00:00:00Z",
            "2009-10-12T00:00:00.1aZ",
        ] {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
    }
}
