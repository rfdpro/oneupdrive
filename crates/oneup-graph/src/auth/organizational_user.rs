use std::fmt;
use std::str::FromStr;

use reqwest::{StatusCode, header};
use serde::Deserialize;

use super::{Auth, is_nonzero_guid};
use crate::{Error, Result};

const GRAPH_ME: &str = "https://graph.microsoft.com/v1.0/me?$select=id";
const MAX_ME_RESPONSE: usize = 4096;

/// An organizational user's immutable Entra object ID in the selected tenant.
#[derive(Clone, PartialEq, Eq)]
pub struct OrganizationalUserId(String);

impl FromStr for OrganizationalUserId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if !is_nonzero_guid(value) {
            return Err(Error::Invalid("Enter the organizational user object ID as a GUID."));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl fmt::Display for OrganizationalUserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for OrganizationalUserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrganizationalUserId").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct User {
    id: String,
}

impl Auth {
    pub(super) async fn verify_organizational_user(&self, expected: &OrganizationalUserId, token: &str) -> Result<()> {
        #[cfg(not(test))]
        let url = GRAPH_ME;
        #[cfg(test)]
        let url = self.graph_me_for_tests.as_deref().unwrap_or(GRAPH_ME);

        // Graph interprets its own access token. We only compare the returned object ID.
        let mut response = self
            .http
            .get(url)
            .header(header::CACHE_CONTROL, "no-store")
            .bearer_auth(token)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if response.status() != StatusCode::OK {
            self.record_retry_after(&response);
            if response.status() == StatusCode::UNAUTHORIZED && crate::client::claims_challenge(response.headers()) {
                return Err(Error::ClaimsChallenge);
            }
            return Err(Error::refused(
                response.status().as_u16(),
                "organizational account verification",
                "request refused".into(),
            ));
        }

        let invalid = || Error::Auth("invalid organizational account verification response".into());
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(reqwest::Error::without_url)? {
            if chunk.len() > MAX_ME_RESPONSE - body.len() {
                return Err(invalid());
            }
            body.extend_from_slice(&chunk);
        }
        let user: User = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let actual = user.id.parse::<OrganizationalUserId>().map_err(|_| invalid())?;
        if &actual != expected {
            return Err(Error::Invalid("Selected account does not match the configured organizational user."));
        }
        Ok(())
    }
}
