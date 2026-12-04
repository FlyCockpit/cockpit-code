mod device;
mod loopback;

use crate::{Flow, Instance, LoginError, LoginUi, http, store::Credential};
use tokio_util::sync::CancellationToken;

/// Choose a local browser only when the environment indicates a desktop.
pub fn choose_flow(force_device: bool, env: &dyn Fn(&str) -> Option<String>) -> Flow {
    let present = |name| env(name).is_some_and(|s| !s.is_empty());
    if force_device || present("SSH_CONNECTION") || present("SSH_TTY") {
        Flow::Device
    } else if cfg!(target_os = "macos") || present("DISPLAY") || present("WAYLAND_DISPLAY") {
        Flow::Loopback
    } else {
        Flow::Device
    }
}
pub(crate) async fn authorize(
    client: &reqwest::Client,
    instance: &Instance,
    flow: Flow,
    machine: &str,
    ui: &dyn LoginUi,
    cancel: &CancellationToken,
) -> Result<Grant, LoginError> {
    let client = http::client_for(client, instance.origin().as_str())?;
    match flow {
        Flow::Loopback => loopback::authorize(&client, instance, machine, ui, cancel).await,
        Flow::Device => device::authorize(&client, instance, machine, ui, cancel).await,
    }
}

// A received grant owns its cleanup even if the receiver disappears.
pub(crate) struct Grant {
    client: reqwest::Client,
    credential: Option<Credential>,
}
impl Grant {
    pub(crate) fn credential(&self) -> &Credential {
        self.credential
            .as_ref()
            .expect("grant exists until installation")
    }
    pub(crate) fn disarm(&mut self) {
        self.credential = None;
    }
    pub(crate) async fn revoke(&mut self) -> bool {
        let Some(credential) = self.credential.take() else {
            return true;
        };
        let client = self.client.clone();
        crate::owned::spawn(async move { credential.revoke(&client).await })
            .await
            .unwrap_or(false)
    }
    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.client
    }
}
impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(credential) = self.credential.take() {
            let client = self.client.clone();
            crate::owned::spawn(async move {
                credential.revoke(&client).await;
            });
        }
    }
}
pub(super) enum Redemption {
    Granted(Grant),
    Pending(http::Reply),
}
pub(super) async fn redeem(
    request: reqwest::RequestBuilder,
    client: &reqwest::Client,
    instance: &Instance,
    cancel: &CancellationToken,
) -> Result<Redemption, LoginError> {
    if cancel.is_cancelled() {
        return Err(LoginError::Cancelled);
    }
    let client = client.clone();
    let instance = instance.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    crate::owned::spawn(async move {
        let result = async {
            let reply = http::send(request).await?;
            if !reply.success() {
                return Ok(Redemption::Pending(reply));
            }
            let credential = Credential::new(&instance, reply.json()?)?;
            Ok(Redemption::Granted(Grant {
                client,
                credential: Some(credential),
            }))
        }
        .await;
        // Sending to a cancelled receiver drops the grant and owns its revocation.
        let _ = sender.send(result);
    });
    let result = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(LoginError::Cancelled),
        result = receiver => result.map_err(|_| LoginError::Protocol("token exchange interrupted; run login again".into()))?,
    };
    if cancel.is_cancelled() {
        if let Ok(Redemption::Granted(mut grant)) = result {
            grant.revoke().await;
        }
        return Err(LoginError::Cancelled);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flow_choice_table() {
        for (force, vars, expected) in [
            (true, vec![("DISPLAY", "x")], Flow::Device),
            (
                false,
                vec![("SSH_CONNECTION", "x"), ("DISPLAY", "x")],
                Flow::Device,
            ),
            (
                false,
                vec![("SSH_TTY", "x"), ("WAYLAND_DISPLAY", "x")],
                Flow::Device,
            ),
            (false, vec![("DISPLAY", "x")], Flow::Loopback),
            (false, vec![("WAYLAND_DISPLAY", "x")], Flow::Loopback),
            (
                false,
                vec![("SSH_TTY", ""), ("DISPLAY", "x")],
                Flow::Loopback,
            ),
            (
                false,
                vec![],
                if cfg!(target_os = "macos") {
                    Flow::Loopback
                } else {
                    Flow::Device
                },
            ),
        ] {
            assert_eq!(
                choose_flow(force, &|name| vars
                    .iter()
                    .find(|v| v.0 == name)
                    .map(|v| v.1.into())),
                expected
            );
        }
    }
}
