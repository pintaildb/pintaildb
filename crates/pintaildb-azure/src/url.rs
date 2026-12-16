// Ported from azure-ext/src/azure_parsed_url.cpp (`ParseUrl`), at the commit
// cpp-baseline/.github/config/extensions/azure.cmake pins @ rust-port-baseline
//
//! The paths of the azure file systems: `(azure|az)://<container>/<path>`, or the fully qualified
//! `(abfs[s]|azure|az)://<account>.<endpoint>/<container>/<path>` and `abfs[s]://<container>@<account>.<endpoint>/<path>`.

use pintaildb_common::{Error, ErrorKind, Result};

/// The prefixes of the Blob Storage file system (`AzureBlobStorageFileSystem::PATH_PREFIX`, `SHORT_PATH_PREFIX`).
pub const BLOB_PREFIXES: [&str; 2] = ["azure://", "az://"];
/// The prefixes of the ADLS Gen2 file system (`AzureDfsStorageFileSystem::PATH_PREFIX`, `UNSECURE_PATH_PREFIX`).
pub const DFS_PREFIXES: [&str; 2] = ["abfss://", "abfs://"];

/// `AzureParsedUrl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub is_fully_qualified: bool,
    /// the scheme and `//`
    pub prefix: String,
    pub storage_account_name: String,
    pub endpoint: String,
    pub container: String,
    pub path: String,
}

impl ParsedUrl {
    /// What a glob puts before each name it lists: the prefix, the account and endpoint where the URL names them,
    /// and the container.
    pub fn container_url(&self) -> String {
        if self.is_fully_qualified {
            format!(
                "{}{}.{}/{}",
                self.prefix, self.storage_account_name, self.endpoint, self.container
            )
        } else {
            format!("{}{}", self.prefix, self.container)
        }
    }
}

fn io_error(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// `ParseUrl`.
pub fn parse_url(url: &str) -> Result<ParsedUrl> {
    let invalid = || {
        io_error(format!(
            "The URL {url} does not match the expected formats: (azure|az)://<container>/[<path>] or the fully \
             qualified one: (abfs[s]|azure|az)://<storage account>.<endpoint>/<container>/[<path>] or \
             abfs[s]://<container>@<storage account>.<endpoint>/[<path>]"
        ))
    };
    let is_dfs = DFS_PREFIXES.iter().any(|prefix| url.starts_with(prefix));
    if !is_dfs && !BLOB_PREFIXES.iter().any(|prefix| url.starts_with(prefix)) {
        return Err(io_error(
            "URL needs to start with azure:// or az:// or abfss:// or abfs://".to_string(),
        ));
    }
    let prefix_end = url.find("//").map_or(0, |at| at + 2);
    let find_from = |c: char, from: usize| url.get(from..).and_then(|rest| rest.find(c)).map(|at| at + from);
    let dot = find_from('.', prefix_end);
    let slash = find_from('/', prefix_end).ok_or_else(invalid)?;
    let at = find_from('@', prefix_end);
    let (is_fully_qualified, storage_account_name, endpoint, container, path);
    if let Some(dot) = dot.filter(|&dot| dot < slash) {
        is_fully_qualified = true;
        if let (true, Some(at)) = (is_dfs, at) {
            // abfs[s]://<container>@<storage account>.<endpoint>/[<path>]
            let path_slash = find_from('/', prefix_end + 1).ok_or_else(invalid)?;
            if at > dot || path_slash < dot {
                return Err(invalid());
            }
            container = url[prefix_end..at].to_string();
            storage_account_name = url[at + 1..dot].to_string();
            endpoint = url[dot + 1..path_slash].to_string();
            path = url[path_slash + 1..].to_string();
        } else {
            // (abfs[s]|azure|az)://<storage account>.<endpoint>/<container>/[<path>]
            let container_slash = find_from('/', dot).ok_or_else(invalid)?;
            let path_slash = find_from('/', container_slash + 1).ok_or_else(invalid)?;
            storage_account_name = url[prefix_end..dot].to_string();
            endpoint = url[dot + 1..container_slash].to_string();
            container = url[container_slash + 1..path_slash].to_string();
            path = url[path_slash + 1..].to_string();
        }
    } else {
        // (azure|az)://<container>/[<path>]: the account comes from the settings or the secret
        container = url[prefix_end..slash].to_string();
        if container.is_empty() {
            return Err(invalid());
        }
        is_fully_qualified = false;
        storage_account_name = String::new();
        endpoint = String::new();
        path = url[slash + 1..].to_string();
    }
    Ok(ParsedUrl {
        is_fully_qualified,
        prefix: url[..prefix_end].to_string(),
        storage_account_name,
        endpoint,
        container,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_fully_qualified_urls() {
        let url = parse_url("az://container/dir/file.csv").unwrap();
        assert!(!url.is_fully_qualified);
        assert_eq!(
            (url.container.as_str(), url.path.as_str()),
            ("container", "dir/file.csv")
        );
        assert_eq!(url.container_url(), "az://container");

        let url = parse_url("azure://acc.blob.core.windows.net/c/x/y.parquet").unwrap();
        assert!(url.is_fully_qualified);
        assert_eq!(url.storage_account_name, "acc");
        assert_eq!(url.endpoint, "blob.core.windows.net");
        assert_eq!((url.container.as_str(), url.path.as_str()), ("c", "x/y.parquet"));
        assert_eq!(url.container_url(), "azure://acc.blob.core.windows.net/c");

        let url = parse_url("abfss://fs@acc.dfs.core.windows.net/a/b.csv").unwrap();
        assert_eq!(url.container, "fs");
        assert_eq!(url.storage_account_name, "acc");
        assert_eq!(url.endpoint, "dfs.core.windows.net");
        assert_eq!(url.path, "a/b.csv");
        assert_eq!(url.prefix, "abfss://");
    }

    #[test]
    fn bad_urls() {
        let message = parse_url("az://x").unwrap_err().to_string();
        assert!(
            message.contains("The URL az://x does not match the expected formats"),
            "{message}"
        );
        assert!(parse_url("az:///x").is_err());
        assert!(parse_url("azure://acc.blob.core.windows.net/c").is_err());
        assert!(parse_url("s3://x/y").is_err());
    }
}
