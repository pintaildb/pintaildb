// Ported from cpp-baseline-httpfs/src/s3/s3_provider.cpp (`ReadObjectVersion`, `ParseVersionValue`,
// `GetVersionQueryParameter`, `ApplyReadCondition`, `GetVersionTag`), s3fs.cpp (`S3FileHandle::BuildReadConfig`,
// `S3FileHandle::ReadObjectVersion`), s3_request.cpp (`S3FileSystem::ValidateResponseVersion`, the read condition of
// `CreateHeaders`) and src/http/http_request.cpp (`ThrowIfReadConditionFailed`) @ rust-port-baseline

//! Object versions: which version of an object a store served, and how reads keep to it.
//!
//! - S3 answers with `x-amz-version-id`. With `s3_version_id_pinning`, a handle keeps the version its open saw (or
//!   the metadata cache had) and reads it with `versionId`, so a file overwritten after it was opened is still read
//!   as it was. Without the setting the header is not kept.
//! - GCS answers with `x-goog-generation`, kept always. Reads check that each answer is of the same generation, in
//!   place of the ETag. With a bearer token they also ask for it (`x-goog-if-generation-match`); GCS refuses that
//!   header on HMAC-signed requests, so those check the answer only.
//!
//! - With `s3_enable_deprecated_url_parameters`, the URL can choose a version (`?s3_version_id=`, or
//!   `?gcs_generation=` for GCS): its HEAD and reads ask for that one (`versionId`, `generation`), and it can only be
//!   read.

use super::auth::{AuthParams, Provider};
use crate::client::Response;
use pintaildb_common::file_system::ObjectVersion;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;

/// `GetVersionParameterName`: the URL parameter that chooses a version of this kind.
pub(crate) fn parameter_name(version: &ObjectVersion) -> &'static str {
    match version {
        ObjectVersion::S3VersionId(_) => "s3_version_id",
        ObjectVersion::GcsGeneration(_) => "gcs_generation",
    }
}

/// `GetVersionQueryParameter`: the query parameter of a request for that version, and its value.
pub(crate) fn query_parameter(version: &ObjectVersion) -> (&'static str, &str) {
    match version {
        ObjectVersion::S3VersionId(id) => ("versionId", id),
        ObjectVersion::GcsGeneration(generation) => ("generation", generation),
    }
}

/// `S3Provider::ParseObjectVersion`: the version the URL parameters `parameters` choose, taken out of them.
pub(crate) fn parse_object_version(
    provider: Provider,
    parameters: &mut HashMap<String, String>,
) -> Result<Option<ObjectVersion>> {
    let invalid = |message: String| Error::new(ErrorKind::InvalidInput, message);
    let mut result: Option<ObjectVersion> = None;
    for name in ["s3_version_id", "gcs_generation"] {
        let Some(value) = parameters.get(name) else {
            continue;
        };
        if name == "gcs_generation" && provider != Provider::Gcs {
            return Err(invalid(format!("{name} is only supported for GCS URLs")));
        }
        if let Some(previous) = &result {
            return Err(invalid(format!(
                "{name} and {} cannot be combined",
                parameter_name(previous)
            )));
        }
        result = Some(if name == "s3_version_id" {
            if value.is_empty() {
                return Err(invalid(format!("{name} cannot be empty")));
            }
            ObjectVersion::S3VersionId(value.clone())
        } else {
            ObjectVersion::GcsGeneration(parse_generation(value)?)
        });
        parameters.remove(name);
    }
    Ok(result)
}

/// `ParseVersionValue` of a GCS generation: a positive 64-bit decimal, as written without leading zeros.
fn parse_generation(value: &str) -> Result<String> {
    let invalid = || {
        Error::new(
            ErrorKind::InvalidInput,
            "gcs_generation must be a positive uint64 decimal",
        )
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    match value.parse::<u64>() {
        Ok(0) | Err(_) => Err(invalid()),
        Ok(generation) => Ok(generation.to_string()),
    }
}

/// `S3Provider::ReadObjectVersion`: the version a response says it is of, if it says.
pub(crate) fn read_object_version(provider: Provider, response: &Response) -> Result<Option<ObjectVersion>> {
    let generations: Vec<&str> = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-goog-generation"))
        .map(|(_, value)| value.as_str())
        .collect();
    if provider == Provider::Gcs && !generations.is_empty() {
        let mut result: Option<String> = None;
        for value in generations {
            let generation = parse_generation(value)?;
            if result.as_ref().is_some_and(|result| *result != generation) {
                return Err(Error::new(
                    ErrorKind::Io,
                    "Conflicting x-goog-generation response headers",
                ));
            }
            result = Some(generation);
        }
        return Ok(result.map(ObjectVersion::GcsGeneration));
    }
    Ok(response
        .header("x-amz-version-id")
        .filter(|value| !value.is_empty())
        .map(|value| ObjectVersion::S3VersionId(value.to_string())))
}

/// `S3FileHandle::ReadObjectVersion`: [`read_object_version`], an S3 version id kept only with
/// `s3_version_id_pinning`.
pub(crate) fn handle_version(provider: Provider, response: &Response, pinning: bool) -> Result<Option<ObjectVersion>> {
    Ok(read_object_version(provider, response)?
        .filter(|version| pinning || !matches!(version, ObjectVersion::S3VersionId(_))))
}

/// `S3Provider::GetVersionTag`: what changes when the object does, for the caches that keep its contents.
pub(crate) fn version_tag(version: Option<&ObjectVersion>, etag: &str) -> String {
    match version {
        Some(ObjectVersion::GcsGeneration(generation)) => format!("gcs-generation:{generation}"),
        _ => etag.to_string(),
    }
}

/// What `BuildReadConfig` makes of a handle's object version: what its reads send and check of it.
#[derive(Debug, Clone, Default)]
pub(crate) struct VersionRead {
    /// `object_version` of an S3 handle with `s3_version_id_pinning`: `versionId` of its reads
    version_id: Option<String>,
    /// `GCS_GENERATION_MATCH`: the generation its reads must be of, in place of the ETag
    generation: Option<String>,
    /// whether reads ask for that generation (`x-goog-if-generation-match`)
    generation_header: bool,
    /// a GCS generation the URL chose: reads ask for it by `generation`
    generation_query: bool,
}

impl VersionRead {
    /// `S3FileHandle::BuildReadConfig` of a handle whose URL chose `requested`, or whose open saw `version`;
    /// `etag_checks` is the read check C++ calls `validate_etag` (off with `unsafe_disable_etag_checks`).
    pub(crate) fn new(
        requested: Option<&ObjectVersion>,
        version: Option<&ObjectVersion>,
        pinning: bool,
        etag_checks: bool,
        params: &AuthParams,
    ) -> Self {
        match requested {
            Some(ObjectVersion::S3VersionId(id)) => {
                return Self {
                    version_id: Some(id.clone()),
                    ..Self::default()
                };
            }
            // the generation chosen is checked in place of the ETag, whatever `unsafe_disable_etag_checks` says
            Some(ObjectVersion::GcsGeneration(generation)) => {
                return Self {
                    generation: Some(generation.clone()),
                    generation_query: true,
                    ..Self::default()
                };
            }
            None => {}
        }
        match version {
            Some(ObjectVersion::GcsGeneration(generation)) if etag_checks => Self {
                generation: Some(generation.clone()),
                generation_header: params.is_bearer(),
                ..Self::default()
            },
            Some(ObjectVersion::S3VersionId(id)) if pinning => Self {
                version_id: Some(id.clone()),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }

    /// Whether the generation is checked in place of the ETag (`validate_etag = false`).
    pub(crate) fn replaces_etag_check(&self) -> bool {
        self.generation.is_some()
    }

    /// The GCS generation a whole download must be of for the handle to read it, and whether the URL chose it
    /// ([`crate::CachedCheck`]).
    pub(crate) fn cached_generation(&self) -> Option<(String, bool)> {
        self.generation
            .clone()
            .map(|generation| (generation, self.generation_query))
    }

    /// Whether reads name their version, which then asks for no ETag (`condition = {}`).
    pub(crate) fn pins(&self) -> bool {
        self.version_id.is_some() || self.generation_query
    }

    /// `GetVersionQueryParameter`: the query of a read.
    pub(crate) fn query(&self) -> Vec<(&'static str, &str)> {
        match (&self.version_id, &self.generation) {
            (Some(id), _) => vec![("versionId", id.as_str())],
            (None, Some(generation)) if self.generation_query => vec![("generation", generation.as_str())],
            _ => Vec::new(),
        }
    }

    /// `ApplyReadCondition`: the headers of a read.
    pub(crate) fn headers(&self) -> Vec<(String, String)> {
        match &self.generation {
            Some(generation) if self.generation_header => {
                vec![("x-goog-if-generation-match".to_string(), generation.clone())]
            }
            _ => Vec::new(),
        }
    }

    /// The error of a read of `url` answered with `response` (`ThrowIfReadConditionFailed`, then
    /// `ValidateResponseVersion`): a 412 to the generation asked for, or an answer of another generation.
    pub(crate) fn check(&self, url: &str, provider: Provider, response: &Response) -> Result<()> {
        let Some(expected) = &self.generation else {
            return Ok(());
        };
        if response.status == 412 && self.generation_header {
            return Err(Error::new(
                ErrorKind::Http,
                format!(
                    "Object version on reading file \"{url}\" changed after it was opened: the server rejected {expected}"
                ),
            ));
        }
        if !(200..300).contains(&response.status) {
            return Ok(());
        }
        match read_object_version(provider, response)? {
            Some(ObjectVersion::GcsGeneration(actual)) if actual == *expected => Ok(()),
            None => Ok(()),
            Some(actual) => {
                let actual = match actual {
                    ObjectVersion::GcsGeneration(value) | ObjectVersion::S3VersionId(value) => value,
                };
                Err(Error::new(
                    ErrorKind::Http,
                    format!(
                        "GCS generation on reading file \"{url}\" was initially {expected} and now it returned {actual}"
                    ),
                ))
            }
        }
    }

    /// The version a successful read is of, where its answer does not say (`FullDownload`: a conditional or
    /// version-selected GET identifies its bytes).
    pub(crate) fn implied_version(&self) -> Option<ObjectVersion> {
        if let Some(id) = &self.version_id {
            return Some(ObjectVersion::S3VersionId(id.clone()));
        }
        self.generation.clone().map(ObjectVersion::GcsGeneration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(headers: &[(&str, &str)]) -> Response {
        Response {
            status: 200,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: bytes::Bytes::new(),
            url: String::new(),
            reason: String::new(),
            throttled_retries: 0,
        }
    }

    #[test]
    fn versions_are_read_as_the_provider_gives_them() {
        let s3 = response(&[("x-amz-version-id", "v1"), ("x-goog-generation", "7")]);
        assert_eq!(
            read_object_version(Provider::S3, &s3).unwrap(),
            Some(ObjectVersion::S3VersionId("v1".into()))
        );
        assert_eq!(
            read_object_version(Provider::Gcs, &s3).unwrap(),
            Some(ObjectVersion::GcsGeneration("7".into()))
        );
        // an S3 version id is kept only when pinning
        assert_eq!(handle_version(Provider::S3, &s3, false).unwrap(), None);
        assert_eq!(
            read_object_version(Provider::S3, &response(&[("x-amz-version-id", "")])).unwrap(),
            None
        );
        for bad in ["0", "-1", "1.0", "1e3", "18446744073709551616", ""] {
            let error = read_object_version(Provider::Gcs, &response(&[("x-goog-generation", bad)])).unwrap_err();
            assert_eq!(
                error.message, "gcs_generation must be a positive uint64 decimal",
                "{bad}"
            );
        }
        let conflicting = response(&[("x-goog-generation", "1"), ("x-goog-generation", "2")]);
        assert_eq!(
            read_object_version(Provider::Gcs, &conflicting).unwrap_err().message,
            "Conflicting x-goog-generation response headers"
        );
        assert_eq!(
            version_tag(Some(&ObjectVersion::GcsGeneration("7".into())), "\"e\""),
            "gcs-generation:7"
        );
        assert_eq!(
            version_tag(Some(&ObjectVersion::S3VersionId("v".into())), "\"e\""),
            "\"e\""
        );
    }
}
