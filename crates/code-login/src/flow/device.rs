use crate::{
    Instance, LoginError, LoginUi, Notice,
    contract::{self, DEVICE_DISABLED, DeviceResponse},
    http,
};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) async fn authorize(
    client: &reqwest::Client,
    instance: &Instance,
    machine: &str,
    ui: &dyn LoginUi,
    cancel: &CancellationToken,
) -> Result<super::Grant, LoginError> {
    let endpoint = instance
        .metadata()
        .device()
        .filter(|_| instance.oauth().device_enabled())
        .ok_or_else(|| LoginError::Protocol(DEVICE_DISABLED.into()))?;
    let initial = http::send(client.post(endpoint).form(&contract::device_form(
        instance.oauth().client_id(),
        instance.oauth().resource(),
        &instance.oauth().scope(),
        machine,
    )));
    let reply = tokio::select! { biased; _ = cancel.cancelled() => return Err(LoginError::Cancelled), result = initial => result? };
    if !reply.success() {
        let message = match reply.oauth_error() {
            "unauthorized_client" => DEVICE_DISABLED.to_owned(),
            "rate_limited" | "slow_down" => format!(
                "device login is rate limited; try again in {} seconds",
                reply.retry_after().unwrap_or(60)
            ),
            code => format!("device login failed ({code}); run login again"),
        };
        return Err(LoginError::Protocol(message));
    }
    let (code, user_code, verification_uri, expires, mut interval) =
        reply.json::<DeviceResponse>()?.into_parts();
    let verification_uri = instance
        .origin()
        .check_url(&verification_uri)
        .map_err(|_| {
            LoginError::Protocol(
                "invalid device verification URL; contact the instance admin".into(),
            )
        })?;
    let expected = instance
        .origin()
        .check_url(instance.oauth().verification_uri())?;
    if verification_uri.query().is_some()
        || verification_uri.fragment().is_some()
        || verification_uri != expected
    {
        return Err(LoginError::Protocol(
            "invalid device verification URL; contact the instance admin".into(),
        ));
    }
    let verification_uri = verification_uri.to_string();
    let user_code = display_code(&user_code)?;
    let mut server_interval = interval;
    let deadline = Instant::now() + Duration::from_secs(expires);
    ui.notice(Notice::DeviceCode {
        verification_uri,
        user_code,
        expires_in_secs: expires,
    });
    loop {
        tokio::select! { biased;
            _ = cancel.cancelled() => return Err(LoginError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(expired()),
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {},
        }
        let reply = super::redeem(
            client
                .post(instance.metadata().token())
                .form(&contract::device_token_form(
                    instance.oauth().client_id(),
                    instance.oauth().resource(),
                    code.expose(),
                )),
            client,
            instance,
            cancel,
        )
        .await;
        let reply = match reply {
            Ok(super::Redemption::Granted(grant)) => return Ok(grant),
            Ok(super::Redemption::Pending(reply)) if !reply.status().is_server_error() => reply,
            Ok(_) | Err(LoginError::Network(_)) => {
                interval = interval.saturating_mul(2).clamp(1, 600);
                continue;
            }
            Err(error) => return Err(error),
        };
        interval = server_interval;
        if reply.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            interval = interval
                .saturating_add(5)
                .max(reply.retry_after().unwrap_or(0))
                .min(600);
            server_interval = interval;
            continue;
        }
        match reply.oauth_error() {
            "authorization_pending" => {}
            "slow_down" | "rate_limited" => {
                server_interval = server_interval.saturating_add(5).min(600);
                interval = server_interval;
            }
            "access_denied" => {
                return Err(LoginError::Denied(
                    "the request was denied in the browser".into(),
                ));
            }
            "expired_token" => return Err(expired()),
            "invalid_grant" => {
                return Err(LoginError::Protocol(
                    "the device code is no longer valid; run login again".into(),
                ));
            }
            code => {
                return Err(LoginError::Protocol(format!(
                    "device approval failed ({code}); run login again"
                )));
            }
        }
    }
}
fn expired() -> LoginError {
    LoginError::TimedOut("the code expired; run the login again".into())
}

fn display_code(code: &str) -> Result<String, LoginError> {
    let code = code.to_ascii_uppercase();
    let compact = if code.is_ascii() && code.len() == 9 && code.as_bytes()[4] == b'-' {
        format!("{}{}", &code[..4], &code[5..])
    } else {
        code
    };
    if compact.len() != 8
        || !compact
            .bytes()
            .all(|b| b"BCDFGHJKLMNPQRSTVWXZ".contains(&b))
    {
        return Err(LoginError::Protocol(
            "invalid device user code; contact the instance admin".into(),
        ));
    }
    Ok(format!("{}-{}", &compact[..4], &compact[4..]))
}
