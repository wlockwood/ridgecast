//! The native client for Sink's authenticated application-link endpoint.

use std::io::Read as _;
use std::time::Duration;

use reqwest::blocking::{Client, RequestBuilder};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::app::credential_store::{Store, StoreError};

pub(in crate::app) const DEFAULT_ORIGIN: &str = "https://go.ridgecast.org";
const ENDPOINT: &str = "/api/link/shorten";
const MAX_RESPONSE_BYTES: u64 = 192 * 1024;
const UNKNOWN_OUTCOME: &str =
    "Could not confirm whether Sink created a link. Check the Sink dashboard before trying again.";

pub(in crate::app) struct SinkOrigin(Url);

impl SinkOrigin {
    pub(in crate::app) fn parse(input: &str) -> Result<Self, String> {
        Url::parse(input.trim())
            .ok()
            .filter(|url| {
                https_without_credentials(url)
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && !input.contains('@')
                    && url.as_str().len() <= 512
            })
            .map(Self)
            .ok_or_else(|| "Enter an HTTPS server origin, such as https://go.ridgecast.org, without a path or credentials.".into())
    }

    pub(in crate::app) fn name(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    pub(in crate::app) fn save_token(&self, token: &str) -> Result<(), String> {
        // The managed tokens are ASCII bearer credentials. Bound input before
        // handing it to either OS store or constructing a request header.
        if !valid_token(token) {
            return Err("Enter a valid Sink Application Links create token.".into());
        }
        Store::Sink
            .save(&self.name(), token)
            .map_err(sink_store_error)
    }

    fn load_token(&self) -> Result<Zeroizing<String>, String> {
        Store::Sink.load(&self.name()).map_err(sink_store_error)
    }

    pub(in crate::app) fn shorten(&self, destination: &str) -> Result<String, String> {
        use crate::engine::download_tracker::{DownloadControlState, control_state};

        if control_state() == DownloadControlState::Offline {
            return Err("Turn off Work Offline to create a short link.".into());
        }
        let token = self.load_token()?;
        if !valid_token(&token) {
            return Err(
                "Replace the saved token with a valid Sink Application Links create token.".into(),
            );
        }
        let client = native_client()?;
        let response = self
            .request(&client, &token, destination)?
            .send()
            // The request might have committed even if no response arrived.
            .map_err(|_| UNKNOWN_OUTCOME)?;
        drop(token);
        if response.status() != StatusCode::CREATED {
            return Err(status_message(response.status()));
        }
        let mut body = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|_| UNKNOWN_OUTCOME)?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(UNKNOWN_OUTCOME.into());
        }
        self.short_link(&body)
    }

    fn request(
        &self,
        client: &Client,
        token: &Zeroizing<String>,
        destination: &str,
    ) -> Result<RequestBuilder, String> {
        let url = Url::parse(destination).map_err(|_| "The generated GeoJSON link is invalid.")?;
        if !https_without_credentials(&url)
            || url.host_str() != Some("geojson.io")
            || url.port().is_some()
            || url.fragment().is_none()
        {
            return Err("Shortening requires a generated HTTPS geojson.io map link.".into());
        }
        Ok(self.post(client, token, destination))
    }

    fn post(
        &self,
        client: &Client,
        token: &Zeroizing<String>,
        destination: &str,
    ) -> RequestBuilder {
        let mut endpoint = self.0.clone();
        endpoint.set_path(ENDPOINT);
        client
            .post(endpoint)
            .bearer_auth(token.as_str())
            .json(&ShortenRequest {
                // Preserve the complete encoded fragment, including its padding.
                url: destination,
            })
    }

    fn short_link(&self, body: &[u8]) -> Result<String, String> {
        let response: ShortenResponse =
            serde_json::from_slice(body).map_err(|_| UNKNOWN_OUTCOME)?;
        let url = Url::parse(&response.short_link).map_err(|_| UNKNOWN_OUTCOME)?;
        if !https_without_credentials(&url) || url.origin() != self.0.origin() {
            return Err("Sink returned a short link outside the configured server. Check the Sink dashboard before trying again.".into());
        }
        Ok(response.short_link)
    }
}

fn sink_store_error(error: StoreError) -> String {
    match error {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        StoreError::Missing => "Save a Sink Application Links create token for this server in Short-link settings.",
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        StoreError::Read => "Could not read the create token from the OS credential store.",
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        StoreError::Write => "Could not save the create token in the OS credential store.",
        #[cfg(target_os = "linux")]
        StoreError::MissingHelper => "Install secret-tool and unlock your desktop keyring to use a Sink create token.",
        #[cfg(not(any(windows, target_os = "linux")))]
        StoreError::Unsupported => "RidgeCast short links require Windows Credential Manager or a Linux Secret Service keyring.",
    }
    .into()
}

fn native_client() -> Result<Client, String> {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| "Could not start the secure short-link client.".into())
}

fn https_without_credentials(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 2560
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
}

fn status_message(status: StatusCode) -> String {
    match status.as_u16() {
        400 => "Sink rejected the map URL. Check that the server supports long GeoJSON links.",
        401 => "Sink rejected the create token. Enter a valid Application Links token for this server.",
        403 => "Sink blocked the request. Ask the operator to allow https://geojson.io and check any access policy.",
        409 => "Sink reported a conflict. Check the token and allowed destination before trying again.",
        413 => "Sink rejected the request because the map URL is too large.",
        423 => "Ask the Sink operator to finish the link-storage migration.",
        _ if status.is_redirection() => "Sink redirected the request. Check the configured HTTPS server origin.",
        _ if status.is_server_error() => UNKNOWN_OUTCOME,
        _ => return format!("Sink rejected the request (HTTP {}).", status.as_u16()),
    }.into()
}

#[derive(Serialize)]
struct ShortenRequest<'a> {
    url: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortenResponse {
    short_link: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_origin_is_canonical_and_excludes_other_url_components() {
        assert_eq!(
            SinkOrigin::parse("https://GO.RIDGECAST.ORG:443/")
                .unwrap()
                .name(),
            DEFAULT_ORIGIN
        );
        assert_eq!(
            SinkOrigin::parse("https://go.ridgecast.org:8443")
                .unwrap()
                .name(),
            "https://go.ridgecast.org:8443"
        );
        for input in [
            "http://go.ridgecast.org",
            "https://user:pass@go.ridgecast.org",
            "https://go.ridgecast.org/path",
            "https://go.ridgecast.org/?q=1",
            "https://go.ridgecast.org/#frag",
        ] {
            assert!(SinkOrigin::parse(input).is_err());
        }
    }

    #[test]
    fn shorten_request_preserves_a_64_kib_destination_and_uses_only_the_create_endpoint() {
        let origin = SinkOrigin::parse(DEFAULT_ORIGIN).unwrap();
        let client = Client::new();
        let token = Zeroizing::new("test-create-token".into());
        let prefix = "https://geojson.io/?zoom=12#data=data:application/json;base64,";
        let destination = format!("{}{}%3D", prefix, "x".repeat(65536 - prefix.len() - 3));
        let request = origin
            .request(&client, &token, &destination)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://go.ridgecast.org/api/link/shorten"
        );
        let authorization = &request.headers()[reqwest::header::AUTHORIZATION];
        assert_eq!(authorization, "Bearer test-create-token");
        assert!(authorization.is_sensitive());
        let body: serde_json::Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({"url": destination}));
        assert!(
            origin
                .request(&client, &token, "https://geojson.io.other.example/#data")
                .is_err()
        );
    }

    #[test]
    fn response_returns_the_server_url_verbatim_and_rejects_other_origins() {
        let origin = SinkOrigin::parse(DEFAULT_ORIGIN).unwrap();
        let returned = "https://GO.RIDGECAST.ORG/map-abc%2Ddef";
        let body = serde_json::to_vec(
            &serde_json::json!({ "shortLink": returned, "link": { "ignored": true } }),
        )
        .unwrap();
        assert_eq!(origin.short_link(&body).unwrap(), returned);
        for reply in [
            br#"{"shortLink":"https://other.example/code"}"#.as_slice(),
            br#"{"shortLink":"http://go.ridgecast.org/code"}"#,
            br#"{"shortLink":"https://name@go.ridgecast.org/code"}"#,
            br#"{"link":{"slug":"code"}}"#,
        ] {
            assert!(origin.short_link(reply).is_err());
        }
    }

    #[test]
    fn desktop_rejects_both_non_geojson_destinations_before_sending() {
        let origin = SinkOrigin::parse(DEFAULT_ORIGIN).unwrap();
        let client = native_client().unwrap();
        let token = Zeroizing::new("test-create-token".into());
        for destination in ["https://example.com/#map", "https://example.org/#map"] {
            assert_eq!(
                origin
                    .request(&client, &token, destination)
                    .err()
                    .as_deref(),
                Some("Shortening requires a generated HTTPS geojson.io map link."),
                "desktop accepted {destination}",
            );
        }
    }

    // These explicit deployment checks bypass the desktop's destination guard
    // so that a server-side allowlist regression cannot pass locally.
    fn assert_deployed_allowlist_denies(destination: &str) {
        let origin = SinkOrigin::parse(DEFAULT_ORIGIN).unwrap();
        let token = origin
            .load_token()
            .expect("save the go.ridgecast.org create token first");
        let client = native_client().unwrap();
        let response = origin
            .post(&client, &token, destination)
            .send()
            .expect("go.ridgecast.org could not be reached");
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "Sink should deny {destination}; HTTP 201 means the deployed allowlist admitted it"
        );
        let mut body = Vec::new();
        response
            .take(4097)
            .read_to_end(&mut body)
            .expect("read Sink's denial");
        assert!(body.len() <= 4096, "unexpectedly large denial response");
        let denial: serde_json::Value =
            serde_json::from_slice(&body).expect("expected a JSON denial from Sink itself");
        assert_eq!(
            denial["statusMessage"].as_str(),
            Some("Destination is not allowed"),
            "HTTP 403 should come from Sink's destination allowlist"
        );
    }

    #[test]
    #[ignore = "live go.ridgecast.org allowlist probe using the saved OS credential"]
    fn live_go_ridgecast_denies_example_com() {
        assert_deployed_allowlist_denies("https://example.com/#ridgecast-allowlist-probe");
    }

    #[test]
    #[ignore = "live go.ridgecast.org allowlist probe using the saved OS credential"]
    fn live_go_ridgecast_denies_example_org() {
        assert_deployed_allowlist_denies("https://example.org/#ridgecast-allowlist-probe");
    }
}
