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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_names_match_whole_tokens_and_exclude_auth_socket() {
        for name in [
            "KEY",
            "APIKEY",
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "PASSWD",
            "CREDENTIAL",
            "CREDENTIALS",
            "AUTH",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "AUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "client_SeCrEt",
            "service_credentials_path",
            "GITHUBTOKEN",
            "ACCESSTOKEN",
            "DBPASSWORD",
            "PGPASSWORD",
            "GH_PAT",
            "DB_PASS",
            "MYSQL_PWD",
        ] {
            assert!(is_credential_name(name), "{name}");
        }
        for name in [
            "HOME",
            "PATH",
            "GIT_AUTHOR_NAME",
            "SSH_AUTH_SOCK",
            "ssh_auth_sock",
            "XAUTHORITY",
            "AUTHORIZATION",
            "MONKEY",
            "TOKENIZER",
            "SECRETARY",
            "PWD",
            "OLDPWD",
            "PATH_INFO",
        ] {
            assert!(!is_credential_name(name), "{name}");
        }
    }

    #[test]
    fn command_expansions_collect_only_credential_values_of_at_least_eight_bytes() {
        let mut secrets = Vec::new();
        let expanded = expand_command_with(
            "${HOME}/bin/adapter ${OPENAI_API_KEY} ${APIKEY} ${SHORT_TOKEN} ${SSH_AUTH_SOCK} ${GIT_AUTHOR_NAME} ${XAUTHORITY}",
            &mut secrets,
            |name| Ok(match name {
                "HOME" => "/home/alice",
                "OPENAI_API_KEY" => "expanded-secret",
                "APIKEY" => "12345678",
                "SHORT_TOKEN" => "1234567",
                "SSH_AUTH_SOCK" => "/tmp/auth-socket",
                "GIT_AUTHOR_NAME" => "Alice Example",
                "XAUTHORITY" => "/home/alice/.Xauthority",
                _ => panic!("unexpected variable"),
            }.into()),
        ).unwrap();
        assert!(expanded.starts_with("/home/alice/bin/adapter expanded-secret"));
        assert_eq!(secrets, ["expanded-secret", "12345678"]);
    }

    #[test]
    fn environment_expansion_keeps_substituted_values_opaque() {
        let result = expand_with("prefix-${VALUE}-${SHORT}", |name| {
            Ok(match name {
                "VALUE" => "secret-${NESTED}",
                "SHORT" => "tiny",
                _ => panic!("expanded a substituted value"),
            }
            .into())
        })
        .unwrap();
        assert_eq!(result, "prefix-secret-${NESTED}-tiny");
        assert!(expand_with("${OPEN", |_| panic!("unexpected lookup")).is_err());
    }
}
