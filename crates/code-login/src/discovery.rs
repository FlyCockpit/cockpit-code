use crate::{
    LoginError, Origin,
    contract::{MARKER_PATH, Marker, Metadata, OAuth},
    http,
};

/// A discovered wsmp instance: its endpoints, all on its origin.
#[derive(Clone, Debug)]
pub struct Instance {
    origin: Origin,
    model_api: String,
    oauth: OAuth,
    metadata: Metadata,
}
impl Instance {
    pub fn origin(&self) -> &Origin {
        &self.origin
    }
    pub(crate) fn model_api(&self) -> &str {
        &self.model_api
    }
    pub(crate) fn oauth(&self) -> &OAuth {
        &self.oauth
    }
    pub(crate) fn metadata(&self) -> &Metadata {
        &self.metadata
    }
}

/// Fetch and check the instance's discovery documents.
pub async fn discover(client: &reqwest::Client, origin: &Origin) -> Result<Instance, LoginError> {
    let marker: Marker =
        http::get_json(client, &format!("{}{MARKER_PATH}", origin.as_str())).await?;
    let (model_api, oauth) = marker.validate(origin.as_str())?;
    for url in [
        &model_api,
        oauth.issuer(),
        oauth.metadata_url(),
        oauth.resource(),
        oauth.verification_uri(),
    ] {
        origin.check_url(url)?;
    }
    if oauth.resource() != crate::contract::resource(origin.as_str()) {
        return Err(LoginError::Discovery(
            "unsupported model API resource; contact the instance admin".into(),
        ));
    }
    let model_api = origin.check_url(&model_api)?.to_string();
    let metadata: Metadata = http::get_json(client, oauth.metadata_url()).await?;
    if metadata.issuer() != oauth.issuer() || !metadata.supports_s256() {
        return Err(LoginError::Discovery(
            "OAuth issuer mismatch or S256 unsupported; contact the instance admin".into(),
        ));
    }
    if metadata.revoke().is_none() {
        return Err(LoginError::Discovery(
            "missing revocation endpoint; contact the instance admin".into(),
        ));
    }
    for url in [
        Some(metadata.authorize()),
        Some(metadata.token()),
        metadata.revoke(),
        metadata.device(),
    ]
    .into_iter()
    .flatten()
    {
        origin.check_url(url)?;
    }
    Ok(Instance {
        origin: origin.clone(),
        model_api,
        oauth,
        metadata,
    })
}
