//! Resolve configured environment references and track values to redact from diagnostics.
use super::{ConfigError, Result};
use std::{collections::BTreeMap, env};

pub fn expand(s: &str) -> Result<String> {
    expand_with(s, |name| {
        env::var(name).map_err(|_| ConfigError::MissingVariable(name.into()))
    })
}

/// Environment names whose values should be hidden in command diagnostics:
/// an exact `_`-separated token (or the whole name) such as `KEY`, `TOKEN` or
/// `PAT`, or a name ending in `TOKEN`, `SECRET`, `PASSWORD` or `PASSWD`
/// (`GITHUBTOKEN`, `DBPASSWORD`). Socket paths and the working-directory
/// variables are excluded.
pub fn is_credential_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    if matches!(name.as_str(), "SSH_AUTH_SOCK" | "PWD" | "OLDPWD") {
        return false;
    }
    ["TOKEN", "SECRET", "PASSWORD", "PASSWD"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
        || std::iter::once(name.as_str())
            .chain(name.split('_'))
            .any(|token| {
                matches!(
                    token,
                    "KEY"
                        | "APIKEY"
                        | "TOKEN"
                        | "SECRET"
                        | "PASSWORD"
                        | "PASSWD"
                        | "PASS"
                        | "PWD"
                        | "PAT"
                        | "CREDENTIAL"
                        | "CREDENTIALS"
                        | "AUTH"
                )
            })
}

pub(super) fn expand_command_with(
    s: &str,
    redaction_values: &mut Vec<String>,
    mut lookup: impl FnMut(&str) -> Result<String>,
) -> Result<String> {
    expand_with(s, |name| {
        let value = lookup(name)?;
        if is_credential_name(name) && value.len() >= 8 {
            redaction_values.push(value.clone());
        }
        Ok(value)
    })
}

pub(super) fn expand_with(
    s: &str,
    mut lookup: impl FnMut(&str) -> Result<String>,
) -> Result<String> {
    let mut result = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        let Some(end) = rest.find('}') else {
            return Err(ConfigError::Invalid(
                "unterminated environment reference".into(),
            ));
        };
        let name = &rest[..end];
        result.push_str(&lookup(name)?);
        rest = &rest[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}
pub(super) fn expand_map(map: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    map.iter()
        .map(|(k, v)| Ok((k.clone(), expand(v)?)))
        .collect()
}
