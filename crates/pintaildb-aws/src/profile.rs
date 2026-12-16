// Ported from what the C++ baseline's aws extension (src/aws_secret.cpp: `GetAwsProfile`, at the commit
// ../cpp-baseline pins in .github/config/extensions/aws.cmake) uses of the AWS SDK for C++: `GetConfigProfileName`,
// `GetConfigProfileFilename`, `GetCredentialsProfileFilename` and `AWSConfigFileProfileConfigLoader`.
//
//! The shared AWS files: `~/.aws/config` (`AWS_CONFIG_FILE`), whose sections are `[default]`, `[profile name]` and
//! `[sso-session name]`, and `~/.aws/credentials` (`AWS_SHARED_CREDENTIALS_FILE`), whose sections are the profile
//! names. A key is `name = value`; `#` and `;` start a comment line, and an indented line continues the key before it
//! (a nested setting, which nothing here reads).

use crate::Environment;
use std::collections::BTreeMap;

/// The keys of a section, by lower-case name.
pub type Section = BTreeMap<String, String>;

/// The sections of a file, by name (`profile` stripped, `sso-session` kept as a prefix).
#[derive(Debug, Default, Clone)]
pub struct ProfileFile {
    pub sections: BTreeMap<String, Section>,
}

impl ProfileFile {
    /// Parses a file. In the config file (`config` true) a profile other than `default` is `[profile name]`; a
    /// section that is neither is left out, as the SDK does.
    pub fn parse(text: &str, config: bool) -> Self {
        let mut file = Self::default();
        let mut current: Option<String> = None;
        let mut last_key: Option<String> = None;
        for raw in text.lines() {
            let line = raw.trim_end();
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') {
                last_key = None;
                current = trimmed
                    .strip_prefix('[')
                    .and_then(|rest| rest.split(']').next())
                    .and_then(|name| section_name(name.trim(), config));
                if let Some(name) = &current {
                    file.sections.entry(name.clone()).or_default();
                }
                continue;
            }
            let Some(section) = current.as_ref() else {
                continue;
            };
            if line.starts_with([' ', '\t']) && last_key.is_some() {
                // a nested setting of the key before
                continue;
            }
            if let Some((key, value)) = trimmed.split_once('=') {
                let key = key.trim().to_lowercase();
                let value = strip_comment(value.trim()).to_string();
                last_key = Some(key.clone());
                file.sections.entry(section.clone()).or_default().insert(key, value);
            }
        }
        file
    }

    /// The profile `name`.
    pub fn profile(&self, name: &str) -> Option<&Section> {
        self.sections.get(name)
    }

    /// The `[sso-session name]` section.
    pub fn sso_session(&self, name: &str) -> Option<&Section> {
        self.sections.get(&format!("sso-session {name}"))
    }
}

/// The name a section header gives, if it is one the file can have.
fn section_name(header: &str, config: bool) -> Option<String> {
    if !config {
        return Some(header.to_string());
    }
    if header == "default" {
        return Some(header.to_string());
    }
    if let Some(name) = header.strip_prefix("profile ") {
        return Some(name.trim().to_string());
    }
    if let Some(name) = header.strip_prefix("sso-session ") {
        return Some(format!("sso-session {}", name.trim()));
    }
    None
}

/// A value's inline comment (` #` or ` ;` after it) is not part of it.
fn strip_comment(value: &str) -> &str {
    let mut end = value.len();
    for marker in [" #", "\t#", " ;", "\t;"] {
        if let Some(position) = value.find(marker) {
            end = end.min(position);
        }
    }
    value[..end].trim_end()
}

/// `GetConfigProfileName`: `AWS_PROFILE`, then `AWS_DEFAULT_PROFILE`, then `default`.
pub fn profile_name(env: &Environment) -> String {
    env.var("AWS_PROFILE")
        .or_else(|| env.var("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".to_string())
}

/// `GetConfigProfileFilename`: `AWS_CONFIG_FILE`, or `~/.aws/config`.
pub fn config_file_path(env: &Environment) -> String {
    env.var("AWS_CONFIG_FILE")
        .unwrap_or_else(|| format!("{}/.aws/config", env.home().trim_end_matches('/')))
}

/// `GetCredentialsProfileFilename`: `AWS_SHARED_CREDENTIALS_FILE`, or `~/.aws/credentials`.
pub fn credentials_file_path(env: &Environment) -> String {
    env.var("AWS_SHARED_CREDENTIALS_FILE")
        .unwrap_or_else(|| format!("{}/.aws/credentials", env.home().trim_end_matches('/')))
}

/// The config file, empty when it cannot be read.
pub fn config_file(env: &Environment) -> ProfileFile {
    let text = std::fs::read_to_string(config_file_path(env)).unwrap_or_default();
    ProfileFile::parse(&text, true)
}

/// The credentials file, empty when it cannot be read.
pub fn credentials_file(env: &Environment) -> ProfileFile {
    let text = std::fs::read_to_string(credentials_file_path(env)).unwrap_or_default();
    ProfileFile::parse(&text, false)
}

/// The keys of profile `name` in both files, those of the credentials file winning; `None` if neither has it.
pub fn merged_profile(env: &Environment, name: &str) -> Option<Section> {
    let config = config_file(env);
    let credentials = credentials_file(env);
    let (a, b) = (config.profile(name), credentials.profile(name));
    if a.is_none() && b.is_none() {
        return None;
    }
    let mut merged = a.cloned().unwrap_or_default();
    if let Some(b) = b {
        merged.extend(b.iter().map(|(key, value)| (key.clone(), value.clone())));
    }
    Some(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_and_credentials_files() {
        let config = ProfileFile::parse(
            "# comment\n[default]\nregion = eu-west-1 # inline\n[profile dev]\nrole_arn=arn:aws:iam::1:role/r\n\
             s3 =\n  max_concurrent_requests = 10\nsource_profile = default\n[sso-session corp]\nsso_region = \
             us-east-2\n[stray]\nregion = x\n",
            true,
        );
        assert_eq!(config.profile("default").unwrap()["region"], "eu-west-1");
        let dev = config.profile("dev").unwrap();
        assert_eq!(dev["role_arn"], "arn:aws:iam::1:role/r");
        assert_eq!(dev["source_profile"], "default");
        assert!(!dev.contains_key("max_concurrent_requests"));
        assert_eq!(config.sso_session("corp").unwrap()["sso_region"], "us-east-2");
        assert!(config.profile("stray").is_none());

        let credentials = ProfileFile::parse("[stray]\nAWS_ACCESS_KEY_ID = AK\n; c\n", false);
        assert_eq!(credentials.profile("stray").unwrap()["aws_access_key_id"], "AK");
    }
}
