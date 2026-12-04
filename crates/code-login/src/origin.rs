use crate::LoginError;
use url::Url;

/// An instance origin: `scheme://host[:port]`, lower-case, no path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin(String);
impl Origin {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub(crate) fn check_url(&self, value: &str) -> Result<Url, LoginError> {
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) || value.contains('\\') {
            return Err(LoginError::Discovery(
                "invalid endpoint URL; contact the instance admin".into(),
            ));
        }
        let url = Url::parse(value).map_err(|_| {
            LoginError::Discovery("invalid endpoint URL; contact the instance admin".into())
        })?;
        if has_userinfo(value)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.origin().ascii_serialization() != self.0
            || url.fragment().is_some()
        {
            return Err(LoginError::Discovery(
                "an endpoint is outside the instance origin; contact the instance admin".into(),
            ));
        }
        Ok(url)
    }
}
impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn has_userinfo(value: &str) -> bool {
    value
        .split_once("://")
        .map_or(value, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|authority| authority.contains('@'))
}

/// Normalize a host or URL to an origin (HTTPS only; HTTP for loopback hosts).
pub fn parse_instance(input: &str) -> Result<Origin, LoginError> {
    let input = input.trim();
    let fail = || {
        LoginError::Instance(
            "enter an instance host or an HTTPS URL without user information".into(),
        )
    };
    if input.is_empty() {
        return Err(fail());
    }
    let url = if input.contains("://") {
        Url::parse(input)
    } else {
        let local_url = Url::parse(&format!("http://{input}")).map_err(|_| fail())?;
        if matches!(
            local_url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]")
        ) {
            Ok(local_url)
        } else {
            Url::parse(&format!("https://{input}"))
        }
    }
    .map_err(|_| fail())?;
    if has_userinfo(input)
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err(fail());
    }
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() == "http" && !local {
        return Err(LoginError::Instance(
            "plain HTTP is allowed only for localhost, 127.0.0.1 or [::1]; use HTTPS".into(),
        ));
    }
    Ok(Origin(url.origin().ascii_serialization()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origin_normalization_and_https_rule() {
        for (input, expected) in [
            ("EXAMPLE.com", "https://example.com"),
            ("https://EXAMPLE.com:443/a?q=x#f", "https://example.com"),
            ("example.com:8080", "https://example.com:8080"),
            ("localhost:8080", "http://localhost:8080"),
            ("localhost:443", "http://localhost:443"),
            ("http://[::1]:80/a", "http://[::1]"),
            ("http://127.0.0.1", "http://127.0.0.1"),
        ] {
            assert_eq!(parse_instance(input).unwrap().as_str(), expected);
        }
        for input in [
            "",
            "https://",
            "https://u:p@example.com",
            "https://@example.com",
            "http://example.com",
            "ftp://localhost",
            "http://127.0.0.2",
            "http://localhost.evil",
        ] {
            assert!(parse_instance(input).is_err(), "{input}");
        }
    }
}
