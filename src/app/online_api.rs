//! The online network wire format and worker-thread HTTP client.

use crate::graph::models::{NodeGroup, NodeId, NodeProfile, SystemProfile};
use crate::graph::routing::MeshState;
use crate::network_file::{BoundedOutput, validate_finite_numbers};
use reqwest::blocking::{Client, ClientBuilder, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode, Url};
use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

mod owner_file;
pub(crate) use owner_file::OwnerFile;

mod working_file;
pub(crate) use working_file::{RecoveryContext, WorkingConnection, WorkingFile};

const NETWORKS_PATH: &str = "/v1/networks";
const ADMIN_TOKEN_PREFIX: &str = "rcadm_";
const MAX_REQUEST_BYTES: u64 = 1536 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_NODES: usize = 1000;
const MAX_CHANGES: usize = MAX_NODES;
const MAX_NODE_BYTES: u64 = 32 * 1024;
const MAX_LABEL_CHARS: usize = 256;
const MAX_CATALOG_ENTRIES: usize = 256;
const MAX_CREATE_GAP: NodeId = 4096;
const MAX_SAFE_REVISION: u64 = (1 << 53) - 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OnlineError {
    InvalidLink,
    InvalidHost,
    InvalidInput,
    InvalidResponse,
    InvalidOwnerFile,
    OwnerFileUnavailable,
    OwnerFileExists,
    OwnerFileChanged,
    CreateConflict,
    NetworkUnpublished,
    HostUpdateRequired,
    PublisherCredential(&'static str),
    Denied,
    ReadOnly,
    Conflict,
    StaleEpoch,
    MetadataConflict,
    NodeConflict,
    NodeIdConflict,
    InvalidReference,
    RequestConflict,
    HostBlocked,
    InvalidProfile(String),
    ConflictingNodes(String),
    ExpiredRequest,
    TooLarge,
    ResponseTooLarge,
    RateLimited,
    Maintenance,
    Offline,
    Unavailable,
    Timeout,
    Redirect,
    Transport,
}

impl fmt::Display for OnlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLink => "Enter a valid RidgeCast HTTPS invitation link.",
            Self::InvalidHost => "Enter a valid HTTPS host without a path or credentials.",
            Self::InvalidInput => "The shared network request contains unsupported data.",
            Self::InvalidResponse => "The shared network host returned an invalid response.",
            Self::InvalidOwnerFile => "This file does not contain a valid RidgeCast online network.",
            Self::OwnerFileUnavailable => "RidgeCast could not read or write the online network file. Check that the file and folder are available.",
            Self::OwnerFileExists => "A file already exists at the selected location. Choose a new name or open the existing file.",
            Self::OwnerFileChanged => "The online network file changed. Open the file again before continuing.",
            Self::CreateConflict => "The host has different creation details for this network ID. Open the matching admin file or start a new online network.",
            Self::NetworkUnpublished => "This network was unpublished. Its admin file cannot recreate it.",
            Self::HostUpdateRequired => "This host does not support creating online networks from RidgeCast. Ask the host operator to update the RidgeCast Worker.",
            Self::PublisherCredential(message) => message,
            Self::Denied => "The shared network credential is invalid, expired, or revoked.",
            Self::ReadOnly => "This credential does not allow the requested change.",
            Self::Conflict => "The shared network changed. Refresh before trying again.",
            Self::StaleEpoch => "The host’s network version changed. Open Review Sync Conflict to compare your draft with the current host data.",
            Self::MetadataConflict => "The shared frequency, groups, or radio systems changed on the host. Open Review Sync Conflict to compare shared settings.",
            Self::NodeConflict => "One or more sites you changed were edited or removed on the host. Open Review Sync Conflict to compare the affected sites.",
            Self::NodeIdConflict => "The host already used an ID for a site you added. Open Review Sync Conflict to review that site.",
            Self::InvalidReference => "A site, group, or radio system referenced by these changes is no longer available. Open Review Sync Conflict to compare the current data.",
            Self::RequestConflict => "The host has a different record for this upload. Open Review Sync Conflict to check what reached the host.",
            Self::HostBlocked => "The server blocked RidgeCast before the shared network could reply. Contact the host operator if this continues.",
            Self::InvalidProfile(message) => return f.write_str(message),
            Self::ConflictingNodes(message) => return f.write_str(message),
            Self::ExpiredRequest => "The upload confirmation window expired. Open Review Sync Conflict to check what reached the host.",
            Self::TooLarge => "The shared network request exceeds the size limit.",
            Self::ResponseTooLarge => "The shared network response exceeds the size limit.",
            Self::RateLimited => "The shared network host is limiting requests. Try again later.",
            Self::Maintenance => "The shared network host is undergoing maintenance.",
            Self::Offline => "Turn off Work Offline in Settings to contact the shared host.",
            Self::Unavailable => "The shared network host is temporarily unavailable.",
            Self::Timeout => "The shared network request timed out.",
            Self::Redirect => "The shared network host tried to redirect the request.",
            Self::Transport => "Could not communicate with the shared network host.",
        })
    }
}

impl std::error::Error for OnlineError {}

impl OnlineError {
    pub(crate) fn is_ambiguous(&self) -> bool {
        matches!(
            self,
            Self::InvalidResponse
                | Self::ResponseTooLarge
                | Self::Transport
                | Self::Timeout
                | Self::Unavailable
                | Self::Redirect
                | Self::HostBlocked
                | Self::ExpiredRequest
        )
    }

    pub(crate) fn is_access_denied(&self) -> bool {
        *self == Self::Denied
    }
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_admin_token(value: &str) -> bool {
    value
        .strip_prefix(ADMIN_TOKEN_PREFIX)
        .is_some_and(|token| lower_hex(token, 64))
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn valid_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
}

fn parse_origin(input: &str) -> Result<Url, OnlineError> {
    let input = input.trim();
    if input.len() > 512 {
        return Err(OnlineError::InvalidHost);
    }
    let qualified;
    let input = if input.contains("://") {
        input
    } else {
        qualified = format!("https://{input}");
        &qualified
    };
    let url = Url::parse(input).map_err(|_| OnlineError::InvalidHost)?;
    if !valid_https(&url)
        || url.path() != "/"
        || url.fragment().is_some()
        || input.trim_end_matches('/') != origin_text(&url)
        || input.ends_with("//")
    {
        return Err(OnlineError::InvalidHost);
    }
    Ok(url)
}

fn origin_text(origin: &Url) -> &str {
    origin.as_str().trim_end_matches('/')
}

#[derive(Clone)]
pub(crate) struct ShareLink {
    origin: Url,
    id: String,
    token: Zeroizing<String>,
}

impl fmt::Debug for ShareLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShareLink").finish_non_exhaustive()
    }
}

impl ShareLink {
    pub(crate) fn parse(input: &str) -> Result<Self, OnlineError> {
        if input.len() > 768 {
            return Err(OnlineError::InvalidLink);
        }
        let url = Url::parse(input).map_err(|_| OnlineError::InvalidLink)?;
        if !valid_https(&url) || url.as_str() != input {
            return Err(OnlineError::InvalidLink);
        }
        let id = url
            .path()
            .strip_prefix("/v1/networks/")
            .ok_or(OnlineError::InvalidLink)?;
        let token = url.fragment().ok_or(OnlineError::InvalidLink)?;
        Self::from_parts(&url.origin().ascii_serialization(), id, token)
    }

    pub(crate) fn from_parts(origin: &str, id: &str, token: &str) -> Result<Self, OnlineError> {
        if !valid_uuid(id) || !lower_hex(token, 64) {
            return Err(OnlineError::InvalidLink);
        }
        Ok(Self {
            origin: parse_origin(origin).map_err(|_| OnlineError::InvalidLink)?,
            id: id.to_owned(),
            token: Zeroizing::new(token.to_owned()),
        })
    }

    pub(crate) fn host(&self) -> &str {
        origin_text(&self.origin)
            .strip_prefix("https://")
            .expect("the invitation origin is HTTPS")
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Constructs the capability URL for an explicit Copy Link action.
    pub(crate) fn format_for_copy(&self) -> String {
        format!(
            "{}{NETWORKS_PATH}/{}#{}",
            origin_text(&self.origin),
            self.id,
            self.token.as_str()
        )
    }
}

fn http_client_builder() -> ClientBuilder {
    Client::builder()
        .user_agent(concat!("RidgeCast/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(REQUEST_TIMEOUT)
}

#[derive(Clone)]
enum ClientAuthority {
    Guest(String),
    Admin(String),
    Publisher,
}

impl ClientAuthority {
    fn network(&self) -> Option<&str> {
        match self {
            Self::Guest(id) | Self::Admin(id) => Some(id),
            Self::Publisher => None,
        }
    }

    fn accepts_access(&self, access: Access) -> bool {
        match self {
            Self::Guest(_) => access.is_guest(),
            Self::Admin(_) => access == Access::Admin,
            Self::Publisher => access == Access::Publisher,
        }
    }
}

#[derive(Clone)]
pub(crate) struct OnlineClient {
    http: Client,
    origin: Url,
    authorization: HeaderValue,
    authority: ClientAuthority,
}

impl fmt::Debug for OnlineClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnlineClient").finish_non_exhaustive()
    }
}

impl OnlineClient {
    #[cfg(test)]
    pub(crate) fn on_test_loopback(mut self, address: std::net::SocketAddr) -> Self {
        assert!(address.ip().is_loopback());
        self.origin = Url::parse(&format!("http://{address}")).unwrap();
        self.http = http_client_builder().build().unwrap();
        self
    }

    pub(crate) fn for_link(link: &ShareLink) -> Result<Self, OnlineError> {
        Self::new(
            link.origin.clone(),
            &link.token,
            ClientAuthority::Guest(link.id.clone()),
        )
    }

    pub(crate) fn for_admin(file: &OwnerFile) -> Result<Self, OnlineError> {
        if file.is_unpublished() {
            return Err(OnlineError::NetworkUnpublished);
        }
        Self::new(
            parse_origin(file.origin())?,
            file.admin_token(),
            ClientAuthority::Admin(file.id().to_owned()),
        )
    }

    pub(crate) fn for_publisher(host: &str, token: &str) -> Result<Self, OnlineError> {
        Self::new(parse_origin(host)?, token, ClientAuthority::Publisher)
    }

    pub(crate) fn publisher_origin(host: &str) -> Result<String, OnlineError> {
        Ok(origin_text(&parse_origin(host)?).to_owned())
    }

    fn new(origin: Url, token: &str, authority: ClientAuthority) -> Result<Self, OnlineError> {
        let valid_token = match authority {
            ClientAuthority::Admin(_) => valid_admin_token(token),
            ClientAuthority::Guest(_) | ClientAuthority::Publisher => lower_hex(token, 64),
        };
        if !valid_token {
            return Err(OnlineError::InvalidInput);
        }
        let bearer = Zeroizing::new(format!("Bearer {token}"));
        let mut authorization =
            HeaderValue::from_str(&bearer).map_err(|_| OnlineError::InvalidInput)?;
        authorization.set_sensitive(true);
        let http = http_client_builder()
            .https_only(true)
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            http,
            origin,
            authorization,
            authority,
        })
    }

    pub(crate) fn origin(&self) -> &str {
        origin_text(&self.origin)
    }

    pub(crate) fn invite_link(&self, id: &str, token: &str) -> Result<ShareLink, OnlineError> {
        self.require_manager()?;
        self.network_url(id, None)?;
        ShareLink::from_parts(self.origin(), id, token)
    }

    fn require_publisher(&self) -> Result<(), OnlineError> {
        if !matches!(self.authority, ClientAuthority::Publisher) {
            return Err(OnlineError::ReadOnly);
        }
        Ok(())
    }

    fn require_manager(&self) -> Result<(), OnlineError> {
        if matches!(self.authority, ClientAuthority::Guest(_)) {
            return Err(OnlineError::ReadOnly);
        }
        Ok(())
    }

    fn networks_url(&self) -> Url {
        let mut url = self.origin.clone();
        url.set_path(NETWORKS_PATH);
        url
    }

    fn network_url(&self, id: &str, suffix: Option<&str>) -> Result<Url, OnlineError> {
        if !valid_uuid(id)
            || self
                .authority
                .network()
                .is_some_and(|network| network != id)
        {
            return Err(OnlineError::InvalidInput);
        }
        let mut url = self.networks_url();
        url.set_path(&format!(
            "{NETWORKS_PATH}/{id}{}",
            suffix.unwrap_or_default()
        ));
        Ok(url)
    }

    pub(crate) fn open(&self, id: &str) -> Result<Snapshot, OnlineError> {
        let mut snapshot: Snapshot =
            self.request(Method::GET, self.network_url(id, None)?, None)?;
        snapshot.validate(Some(id))?;
        if !self.authority.accepts_access(snapshot.access) {
            return Err(OnlineError::InvalidResponse);
        }
        snapshot.sort_records();
        Ok(snapshot)
    }

    /// Older hosts lack this endpoint. Manual refresh still uses the snapshot.
    pub(crate) fn version(&self, id: &str) -> Result<Option<NetworkVersion>, OnlineError> {
        let (response, deadline) =
            self.send(Method::GET, self.network_url(id, Some("/version"))?, None)?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Ok(None);
        }
        let mut version: NetworkVersion = decode_response(response, deadline)?;
        if !valid_epoch(&version.epoch)
            || !valid_revision(version.metadata_revision)
            || version.revisions.len() > MAX_NODES
        {
            return Err(OnlineError::InvalidResponse);
        }
        revisions_by_id(&version.revisions)?;
        version.revisions.sort_unstable_by_key(|row| row.id);
        Ok(Some(version))
    }

    /// A receipt is scoped to the credential presented when its save was sent.
    pub(crate) fn receipt_scope(&self) -> [u8; 32] {
        let digest = ring::digest::digest(&ring::digest::SHA256, self.authorization.as_bytes());
        let mut scope = [0; 32];
        scope.copy_from_slice(digest.as_ref());
        scope
    }

    pub(crate) fn list_networks(&self) -> Result<Vec<NetworkSummary>, OnlineError> {
        self.require_publisher()?;
        let networks: Vec<NetworkSummary> = self.request(Method::GET, self.networks_url(), None)?;
        if networks
            .iter()
            .any(|network| !valid_uuid(&network.id) || !valid_label(&network.title))
        {
            return Err(OnlineError::InvalidResponse);
        }
        Ok(networks)
    }

    pub(crate) fn prepare_publication(
        title: &str,
        data: &SharedData,
    ) -> Result<Vec<u8>, OnlineError> {
        if !valid_label(title) {
            return Err(OnlineError::InvalidProfile(
                "Enter a network title of 1 to 256 characters.".into(),
            ));
        }
        data.validate()?;
        data.validate_metadata_shape()?;
        for node in &data.nodes {
            validate_outgoing_node(node)?;
        }
        encode_request(&PublishRequest { title, data })
    }

    pub(crate) fn publish_prepared(&self, body: Vec<u8>) -> Result<Snapshot, OnlineError> {
        self.require_publisher()?;
        let mut snapshot: Snapshot = self.request(Method::POST, self.networks_url(), Some(body))?;
        snapshot.validate(None)?;
        if snapshot.access != Access::Publisher {
            return Err(OnlineError::InvalidResponse);
        }
        snapshot.sort_records();
        Ok(snapshot)
    }

    pub(crate) fn create_owned(&self, file: &OwnerFile) -> Result<(), OnlineError> {
        self.require_publisher()?;
        if file.is_unpublished() {
            return Err(OnlineError::NetworkUnpublished);
        }
        if self.origin() != file.origin() || !file.is_pending() {
            return Err(OnlineError::InvalidInput);
        }
        let body = encode_request(&CreateOwned {
            id: file.id(),
            title: file.title(),
            admin_token: file.admin_token(),
        })?;
        let mut url = self.networks_url();
        url.set_path("/v1/networks/create");
        let (response, deadline) = self.send(Method::POST, url, Some(body))?;
        decode_creation_response(response, deadline)
    }

    pub(crate) fn save(&self, id: &str, prepared: &PreparedSave) -> Result<SaveReply, OnlineError> {
        if prepared.request.metadata.is_some() {
            self.require_manager()?;
        }
        self.request(
            Method::POST,
            self.network_url(id, Some("/save"))?,
            Some(prepared.body.clone()),
        )
    }

    pub(crate) fn list_invites(&self, id: &str) -> Result<Vec<Invite>, OnlineError> {
        self.require_manager()?;
        let invitations: Vec<Invite> =
            self.request(Method::GET, self.network_url(id, Some("/invites"))?, None)?;
        if invitations.iter().any(|invite| {
            !valid_uuid(&invite.id) || !valid_label(&invite.label) || !invite.access.is_guest()
        }) {
            return Err(OnlineError::InvalidResponse);
        }
        Ok(invitations)
    }

    pub(crate) fn create_invite(
        &self,
        id: &str,
        label: &str,
        access: Access,
        days: u16,
    ) -> Result<CreatedInvite, OnlineError> {
        self.require_manager()?;
        let body = prepare_invite(label, access, days)?;
        let invite: CreatedInvite = self.request(
            Method::POST,
            self.network_url(id, Some("/invites"))?,
            Some(body),
        )?;
        if !valid_uuid(&invite.id) || !lower_hex(&invite.token, 64) {
            return Err(OnlineError::InvalidResponse);
        }
        Ok(invite)
    }

    pub(crate) fn revoke_invite(&self, id: &str, invite_id: &str) -> Result<(), OnlineError> {
        self.require_manager()?;
        if !valid_uuid(invite_id) {
            return Err(OnlineError::InvalidInput);
        }
        let _: Empty = self.request(
            Method::DELETE,
            self.network_url(id, Some(&format!("/invites/{invite_id}")))?,
            None,
        )?;
        Ok(())
    }

    pub(crate) fn delete_network(&self, id: &str) -> Result<(), OnlineError> {
        self.require_manager()?;
        let _: Empty = self.request(Method::DELETE, self.network_url(id, None)?, None)?;
        Ok(())
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
    ) -> Result<T, OnlineError> {
        let (response, deadline) = self.send(method, url, body)?;
        decode_response(response, deadline)
    }

    fn send(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
    ) -> Result<(Response, Instant), OnlineError> {
        #[cfg(test)]
        let test_loopback =
            self.origin.scheme() == "http" && self.origin.host_str() == Some("127.0.0.1");
        #[cfg(not(test))]
        let test_loopback = false;
        if (!valid_https(&url) && !test_loopback)
            || url.origin() != self.origin.origin()
            || url.fragment().is_some()
        {
            return Err(OnlineError::InvalidInput);
        }
        if let Some(network) = self.authority.network() {
            let scoped_id = url
                .path()
                .strip_prefix("/v1/networks/")
                .and_then(|path| path.split('/').next());
            if scoped_id != Some(network) {
                return Err(OnlineError::InvalidInput);
            }
        }
        let mut request = self
            .http
            .request(method, url)
            .timeout(REQUEST_TIMEOUT)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, self.authorization.clone());
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        if !test_loopback
            && crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline
        {
            return Err(OnlineError::Offline);
        }
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        Ok((request.send().map_err(transport_error)?, deadline))
    }
}

fn decode_creation_response(response: Response, deadline: Instant) -> Result<(), OnlineError> {
    match response.status() {
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
            return Err(OnlineError::HostUpdateRequired);
        }
        status if status.is_success() && status != StatusCode::OK => {
            return Err(OnlineError::InvalidResponse);
        }
        _ => {}
    }
    let reply: BTreeMap<String, de::IgnoredAny> = decode_response(response, deadline)?;
    if !reply.is_empty() {
        return Err(OnlineError::InvalidResponse);
    }
    Ok(())
}

fn transport_error(error: reqwest::Error) -> OnlineError {
    if error.is_timeout() {
        OnlineError::Timeout
    } else {
        OnlineError::Transport
    }
}

fn encode_request(value: &impl Serialize) -> Result<Vec<u8>, OnlineError> {
    let mut output = BoundedOutput::new(MAX_REQUEST_BYTES);
    serde_json::to_writer(&mut output, value).map_err(|_| {
        if output.exceeded {
            OnlineError::TooLarge
        } else {
            OnlineError::InvalidInput
        }
    })?;
    Ok(output.bytes)
}

fn decode_response<T: DeserializeOwned>(
    response: Response,
    deadline: Instant,
) -> Result<T, OnlineError> {
    let status = response.status();
    if !status.is_success() {
        #[derive(Deserialize)]
        struct ErrorCode {
            error: String,
        }
        let accepts_error_code = matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::CONFLICT
                | StatusCode::SERVICE_UNAVAILABLE
        );
        let is_json = response.headers().get(CONTENT_TYPE).is_some_and(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.split(';').next())
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
        let code = if accepts_error_code && is_json {
            read_json_limited::<ErrorCode>(response, 1024, deadline).ok()
        } else {
            None
        };
        return Err(response_error(
            status,
            code.as_ref().map(|code| code.error.as_str()),
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(OnlineError::ResponseTooLarge);
    }
    read_json_limited(response, MAX_RESPONSE_BYTES, deadline).map_err(|error| {
        if error == OnlineError::TooLarge {
            OnlineError::ResponseTooLarge
        } else {
            error
        }
    })
}

fn response_error(status: StatusCode, code: Option<&str>) -> OnlineError {
    match (status, code) {
        (StatusCode::BAD_REQUEST, Some("expired_request")) => OnlineError::ExpiredRequest,
        (StatusCode::SERVICE_UNAVAILABLE, Some("maintenance")) => OnlineError::Maintenance,
        (StatusCode::UNAUTHORIZED, Some("access_denied")) => OnlineError::Denied,
        (StatusCode::FORBIDDEN, Some("forbidden")) => OnlineError::ReadOnly,
        (StatusCode::CONFLICT, Some("stale_epoch")) => OnlineError::StaleEpoch,
        (StatusCode::CONFLICT, Some("metadata_conflict")) => OnlineError::MetadataConflict,
        (StatusCode::CONFLICT, Some("node_conflict")) => OnlineError::NodeConflict,
        (StatusCode::CONFLICT, Some("node_id_conflict")) => OnlineError::NodeIdConflict,
        (StatusCode::BAD_REQUEST | StatusCode::CONFLICT, Some("invalid_reference")) => {
            OnlineError::InvalidReference
        }
        (StatusCode::CONFLICT, Some("request_conflict")) => OnlineError::RequestConflict,
        (StatusCode::CONFLICT, Some("create_conflict")) => OnlineError::CreateConflict,
        (StatusCode::CONFLICT, Some("network_unpublished")) => OnlineError::NetworkUnpublished,
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => OnlineError::HostBlocked,
        (StatusCode::CONFLICT, _) => OnlineError::Conflict,
        (StatusCode::PAYLOAD_TOO_LARGE, _) => OnlineError::TooLarge,
        (StatusCode::TOO_MANY_REQUESTS, _) => OnlineError::RateLimited,
        (StatusCode::BAD_REQUEST, _) => OnlineError::InvalidInput,
        (status, _) if status.is_redirection() => OnlineError::Redirect,
        (status, _) if status.is_server_error() => OnlineError::Unavailable,
        _ => OnlineError::InvalidResponse,
    }
}

fn read_json_limited<T: DeserializeOwned>(
    mut input: impl Read,
    limit: usize,
    deadline: Instant,
) -> Result<T, OnlineError> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    // Reqwest's blocking Reader applies its timeout to each read. Also cap
    // the cumulative body read so a slow stream cannot hold the document open.
    loop {
        if Instant::now() >= deadline {
            return Err(OnlineError::Timeout);
        }
        let count = input.read(&mut buffer).map_err(|error| {
            if error.kind() == std::io::ErrorKind::TimedOut {
                OnlineError::Timeout
            } else {
                OnlineError::Transport
            }
        })?;
        if count == 0 {
            break;
        }
        if count > limit - bytes.len() {
            return Err(OnlineError::TooLarge);
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    serde_json::from_slice(&bytes).map_err(|_| OnlineError::InvalidResponse)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Access {
    View,
    Edit,
    Admin,
    Publisher,
}

impl Access {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::View => "Can view",
            Self::Edit => "Can edit",
            Self::Admin => "Administrator",
            Self::Publisher => "Publisher",
        }
    }

    fn is_guest(self) -> bool {
        matches!(self, Self::View | Self::Edit)
    }

    pub(crate) fn can_manage(self) -> bool {
        matches!(self, Self::Publisher | Self::Admin)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkSummary {
    pub(crate) id: String,
    pub(crate) title: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invite {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) access: Access,
    pub(crate) expires_at: u64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreatedInvite {
    pub(crate) id: String,
    #[serde(deserialize_with = "deserialize_token")]
    pub(crate) token: Zeroizing<String>,
}

fn deserialize_token<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(deserializer).map(Zeroizing::new)
}

#[derive(Serialize)]
struct CreateInvitation<'a> {
    label: &'a str,
    access: Access,
    days: u16,
}

fn prepare_invite(label: &str, access: Access, days: u16) -> Result<Vec<u8>, OnlineError> {
    let label = if label.trim().is_empty() { "" } else { label };
    if (!label.is_empty() && !valid_label(label))
        || !access.is_guest()
        || !(1..=365).contains(&days)
    {
        return Err(OnlineError::InvalidInput);
    }
    encode_request(&CreateInvitation {
        label,
        access,
        days,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Serialize)]
struct PublishRequest<'a> {
    title: &'a str,
    data: &'a SharedData,
}

#[derive(Serialize)]
struct CreateOwned<'a> {
    id: &'a str,
    title: &'a str,
    admin_token: &'a str,
}

fn valid_label(value: &str) -> bool {
    !value.trim().is_empty()
        && value.encode_utf16().take(MAX_LABEL_CHARS + 1).count() <= MAX_LABEL_CHARS
}

fn valid_epoch(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_revision(value: u64) -> bool {
    (1..=MAX_SAFE_REVISION).contains(&value)
}

pub(crate) fn new_request_id() -> Result<String, OnlineError> {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| OnlineError::InvalidInput)?;
    let mut id = format!("{}-", crate::timestamp::now_unix_seconds());
    for byte in bytes {
        fmt::Write::write_fmt(&mut id, format_args!("{byte:02x}"))
            .expect("writing to String cannot fail");
    }
    Ok(id)
}

fn valid_request_id(value: &str) -> bool {
    value.split_once('-').is_some_and(|(time, random)| {
        !time.is_empty()
            && time.len() <= 12
            && !time.starts_with('0')
            && time.bytes().all(|byte| byte.is_ascii_digit())
            && time.parse::<u64>().is_ok()
            && lower_hex(random, 32)
    })
}

/// Only these fields cross the network boundary, even as the native node evolves.
const SHARED_NODE_FIELDS: &[&str] = &[
    "repeater",
    "antenna_vertical_response",
    "antenna_pattern",
    "id",
    "name",
    "shortname",
    "attributes",
    "lat",
    "lon",
    "node_type",
    "marker_icon",
    "enabled",
    "hidden",
    "system_id",
    "is_backbone",
    "shared_risk_groups",
    "groups",
    "tx_power_dbm",
    "rx_sensitivity_dbm",
    "receiver_noise_figure_db",
    "noise_equivalent_bandwidth_hz",
    "equipment_configuration_id",
    "noise_floor_mode",
    "measured_noise_floors",
    "antenna_gain_dbi",
    "antenna_height_agl",
    "antenna_height_reference",
    "system_loss_db",
    "antenna_directional",
    "antenna_azimuth_deg",
    "antenna_azimuth_target_id",
    "antenna_front_to_back_db",
    "antenna_elevation_deg",
];

/// Serde's default map deserialization keeps the last duplicate key. An online
/// document should either preserve the author's map exactly or reject it.
struct UniqueMap<V>(BTreeMap<String, V>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for UniqueMap<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Unique<V>(std::marker::PhantomData<V>);
        impl<'de, V: Deserialize<'de>> Visitor<'de> for Unique<V> {
            type Value = UniqueMap<V>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map with unique string keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Self::Value, M::Error> {
                let mut map = BTreeMap::new();
                while let Some((key, value)) = input.next_entry()? {
                    if map.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate shared map key"));
                    }
                }
                Ok(UniqueMap(map))
            }
        }
        deserializer.deserialize_map(Unique(std::marker::PhantomData))
    }
}

fn unique_catalog<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    deserializer: D,
) -> Result<HashMap<String, V>, D::Error> {
    Ok(UniqueMap::deserialize(deserializer)?
        .0
        .into_iter()
        .collect())
}

struct NodeWire<'a>(&'a NodeProfile);

impl Serialize for NodeWire<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        static DEFAULTS: LazyLock<serde_json::Value> = LazyLock::new(|| {
            serde_json::to_value(NodeProfile::default()).expect("the default node is serializable")
        });
        let mut profile = serde_json::to_value(self.0).map_err(serde::ser::Error::custom)?;
        profile
            .as_object_mut()
            .ok_or_else(|| serde::ser::Error::custom("expected node profile"))?
            .retain(|key, value| {
                let key = key.as_str();
                SHARED_NODE_FIELDS.contains(&key)
                    && (matches!(key, "id" | "lat" | "lon") || DEFAULTS.get(key) != Some(value))
            });
        profile.serialize(serializer)
    }
}

fn decode_node<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NodeProfile, D::Error> {
    struct Node;
    impl<'de> Visitor<'de> for Node {
        type Value = NodeProfile;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a portable node profile")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Self::Value, M::Error> {
            let mut fields = serde_json::Map::new();
            while let Some(key) = input.next_key::<String>()? {
                if !SHARED_NODE_FIELDS.contains(&key.as_str()) || fields.contains_key(&key) {
                    return Err(de::Error::custom(
                        "unsupported or duplicate shared node field",
                    ));
                }
                let value = if key == "attributes" {
                    let attributes = input.next_value::<UniqueMap<String>>()?.0;
                    serde_json::to_value(attributes).map_err(de::Error::custom)?
                } else {
                    input.next_value()?
                };
                fields.insert(key, value);
            }
            if !["lat", "lon"]
                .iter()
                .all(|key| fields.get(*key).is_some_and(serde_json::Value::is_number))
            {
                return Err(de::Error::custom("shared node coordinates must be numeric"));
            }
            // Measure the received record before Serde expands optional fields
            // into the native defaults used by NodeProfile.
            check_node_bytes(&fields).map_err(de::Error::custom)?;
            serde_json::from_value(serde_json::Value::Object(fields)).map_err(de::Error::custom)
        }
    }
    deserializer.deserialize_map(Node)
}

fn encode_node<S: Serializer>(node: &NodeProfile, serializer: S) -> Result<S::Ok, S::Error> {
    NodeWire(node).serialize(serializer)
}

mod node_list {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        nodes: &[NodeProfile],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(nodes.iter().map(NodeWire))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<NodeProfile>, D::Error> {
        #[derive(Deserialize)]
        struct Wire(#[serde(deserialize_with = "decode_node")] NodeProfile);
        struct Nodes;
        impl<'de> Visitor<'de> for Nodes {
            type Value = Vec<NodeProfile>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded list of portable nodes")
            }

            fn visit_seq<S: de::SeqAccess<'de>>(
                self,
                mut input: S,
            ) -> Result<Self::Value, S::Error> {
                let mut nodes = Vec::new();
                while let Some(Wire(node)) = input.next_element()? {
                    if nodes.len() == MAX_NODES {
                        return Err(de::Error::custom("too many shared nodes"));
                    }
                    nodes.push(node);
                }
                Ok(nodes)
            }
        }
        deserializer.deserialize_seq(Nodes)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedData {
    pub(crate) frequency_mhz: f64,
    #[serde(deserialize_with = "unique_catalog")]
    pub(crate) systems: HashMap<String, SystemProfile>,
    #[serde(deserialize_with = "unique_catalog")]
    pub(crate) groups: HashMap<String, NodeGroup>,
    #[serde(with = "node_list")]
    pub(crate) nodes: Vec<NodeProfile>,
}

impl fmt::Debug for SharedData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedData")
            .field("node_count", &self.nodes.len())
            .finish_non_exhaustive()
    }
}

fn profile_error(profile: &str, problem: &str) -> OnlineError {
    OnlineError::InvalidProfile(format!("{profile}: {problem}"))
}

fn site_label(node: &NodeProfile) -> String {
    if node.name.trim().is_empty() {
        format!("Site #{}", node.id)
    } else {
        format!("Site {:?} (#{})", short_label(&node.name), node.id)
    }
}

fn short_label(value: &str) -> String {
    value.chars().take(80).collect()
}

fn text_fits(value: &str, limit: usize) -> bool {
    value.encode_utf16().take(limit + 1).count() <= limit
}

fn validate_text(profile: &str, field: &str, text: &str, limit: usize) -> Result<(), OnlineError> {
    if !text_fits(text, limit) {
        return Err(profile_error(
            profile,
            &format!(
                "{field} exceeds the {limit}-character host limit. Shorten it before trying again."
            ),
        ));
    }
    Ok(())
}

fn validate_node_shape(node: &NodeProfile) -> Result<(), OnlineError> {
    let site = site_label(node);
    validate_text(&site, "Site name", &node.name, MAX_LABEL_CHARS)?;
    validate_text(
        &site,
        "Short name",
        node.shortname.as_deref().unwrap_or_default(),
        MAX_LABEL_CHARS,
    )?;
    validate_text(
        &site,
        "Equipment configuration ID",
        node.equipment_configuration_id
            .as_deref()
            .unwrap_or_default(),
        MAX_LABEL_CHARS,
    )?;
    for group in &node.shared_risk_groups {
        if !valid_label(group) {
            return Err(profile_error(
                &site,
                "Each shared-risk group needs a name of 1 to 256 characters.",
            ));
        }
    }
    if node
        .noise_equivalent_bandwidth_hz
        .is_some_and(|bandwidth| bandwidth <= 0.0)
    {
        return Err(profile_error(
            &site,
            "Noise bandwidth must be greater than zero.",
        ));
    }
    for (key, value) in &node.attributes {
        if !valid_label(key) {
            return Err(profile_error(
                &site,
                &format!(
                    "Attribute key {:?} needs a name of 1 to 256 characters.",
                    short_label(key)
                ),
            ));
        }
        validate_text(
            &site,
            "Custom attribute value",
            value,
            MAX_NODE_BYTES as usize,
        )?;
    }
    for noise in &node.measured_noise_floors {
        if noise.noise_equivalent_bandwidth_hz <= 0.0
            || noise
                .center_frequency_hz
                .is_some_and(|frequency| frequency <= 0.0)
            || noise
                .frequency_range_hz
                .is_some_and(|[low, high]| low <= 0.0 || high < low)
            || noise.duration_seconds < 0.0
            || noise.measured_at > MAX_SAFE_REVISION
        {
            return Err(profile_error(
                &site,
                "Check the frequency, bandwidth, duration, and timestamp of the measured noise floors.",
            ));
        }
        validate_text(&site, "Measured noise notes", &noise.notes, 8192)?;
        validate_text(
            &site,
            "Measured noise equipment ID",
            &noise.equipment_configuration_id,
            MAX_LABEL_CHARS,
        )?;
    }
    validate_antenna(
        &site,
        node.antenna_pattern.as_deref(),
        node.antenna_vertical_response.as_ref(),
    )?;
    Ok(())
}

fn validate_outgoing_node(node: &NodeProfile) -> Result<(), OnlineError> {
    validate_node_shape(node)?;
    check_node_bytes(&NodeWire(node)).map_err(|error| match error {
        OnlineError::TooLarge => profile_error(&site_label(node), "The profile exceeds the 32 KiB per-site limit. Reduce custom text, measured noise entries, or antenna pattern samples."),
        _ => profile_error(&site_label(node), "The profile could not be encoded for the host."),
    })
}

fn validate_antenna(
    profile: &str,
    pattern: Option<&crate::graph::antenna_pattern::MeasuredAntennaPattern>,
    vertical: Option<&crate::graph::antenna_pattern::VerticalAntennaResponse>,
) -> Result<(), OnlineError> {
    use crate::graph::antenna_pattern::VerticalAntennaResponse;

    if let Some(pattern) = pattern {
        pattern
            .validate()
            .map_err(|error| profile_error(profile, &error))?;
    }
    if let Some(vertical) = vertical {
        VerticalAntennaResponse::new(vertical.beamwidth_deg, vertical.maximum_attenuation_db)
            .map_err(|error| profile_error(profile, &error))?;
    }
    Ok(())
}

pub(super) fn check_node_bytes(value: &impl Serialize) -> Result<(), OnlineError> {
    let mut output = BoundedOutput::new(MAX_NODE_BYTES);
    serde_json::to_writer(&mut output, value).map_err(|_| {
        if output.exceeded {
            OnlineError::TooLarge
        } else {
            OnlineError::InvalidInput
        }
    })
}

impl SharedData {
    pub(crate) fn capture(state: &MeshState) -> Result<Self, OnlineError> {
        let data = Self::project(state)?;
        data.validate()?;
        Ok(data)
    }

    pub(crate) fn capture_for_publication(state: &MeshState) -> Result<Self, OnlineError> {
        let mut data = Self::project(state)?;
        let ids: HashSet<_> = data.nodes.iter().map(|node| node.id).collect();
        for node in &mut data.nodes {
            if let Some(system) = node
                .system_id
                .as_deref()
                .and_then(SystemProfile::builtin_by_id)
            {
                data.systems
                    .entry(system.id.clone())
                    .or_insert_with(|| system.clone());
            }
            if node
                .antenna_azimuth_target_id
                .is_some_and(|id| !ids.contains(&id))
            {
                node.antenna_azimuth_target_id = None;
            }
        }
        for system in data.systems.values_mut() {
            if system
                .antenna_azimuth_target_id
                .is_some_and(|id| !ids.contains(&id))
            {
                system.antenna_azimuth_target_id = None;
            }
        }
        Ok(data)
    }

    pub(crate) fn project(state: &MeshState) -> Result<Self, OnlineError> {
        if state.nodes.len() > MAX_NODES {
            return Err(profile_error(
                "Shared network",
                "Remove sites to stay within the 1,000-site host limit.",
            ));
        }
        let defaults = NodeProfile::default();
        let mut nodes = state.nodes.clone();
        for node in &mut nodes {
            node.external_key = None;
            node.extensions = Default::default();
            node.radio = defaults.radio;
            node.coverage_range_m = defaults.coverage_range_m;
            node.coverage_resolution_m = defaults.coverage_resolution_m;
            node.coverage_angular_resolution_deg = defaults.coverage_angular_resolution_deg;
            node.range_circles = None;
            node.planning_origin = None;
        }
        let mut data = Self {
            frequency_mhz: state.frequency_mhz,
            systems: state.systems.clone(),
            groups: state.groups.clone(),
            nodes,
        };
        data.normalize_records();
        Ok(data)
    }

    pub(crate) fn into_mesh_state(self, next_node_id: NodeId) -> MeshState {
        MeshState {
            schema_version: Default::default(),
            extensions: Default::default(),
            nodes: self.nodes,
            links: Vec::new(),
            systems: self.systems,
            groups: self.groups,
            frequency_mhz: self.frequency_mhz,
            config: Default::default(),
            next_node_id,
            coverage_hex_resolution_m: None,
            coverage_range_m: None,
            links_inputs: None,
            network_link_cache: None,
        }
    }

    fn validate(&self) -> Result<(), OnlineError> {
        if self.nodes.len() > MAX_NODES {
            return Err(OnlineError::TooLarge);
        }
        if self.systems.len() > MAX_CATALOG_ENTRIES || self.groups.len() > MAX_CATALOG_ENTRIES {
            return Err(profile_error(
                "Shared network",
                "Keep at most 256 radio systems and 256 groups.",
            ));
        }
        if !(1.0..=6000.0).contains(&self.frequency_mhz) {
            return Err(profile_error(
                "Network frequency",
                "Set it between 1 and 6,000 MHz.",
            ));
        }
        for (id, system) in &self.systems {
            if id.is_empty() || id != &system.id || validate_finite_numbers(system).is_err() {
                return Err(profile_error(
                    &system_label(system),
                    "Check the radio system ID and numeric settings.",
                ));
            }
        }
        for (id, group) in &self.groups {
            if id.is_empty() || id.trim() != id || id != &group.id {
                return Err(profile_error(
                    &format!("Group {:?}", short_label(&group.name)),
                    "The group ID is invalid.",
                ));
            }
        }
        let mut ids = HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if crate::headless::query::validate_coordinate(node.lat, node.lon).is_err()
                || validate_finite_numbers(node).is_err()
            {
                return Err(profile_error(
                    &site_label(node),
                    "Check the coordinates and numeric settings.",
                ));
            }
            if !ids.insert(node.id) {
                return Err(profile_error(
                    &site_label(node),
                    "Another site has the same ID.",
                ));
            }
            if let Some(id) = &node.system_id
                && !self.systems.contains_key(id)
            {
                return Err(profile_error(
                    &site_label(node),
                    &format!(
                        "Radio system {:?} is missing. Assign an available system or clear the assignment.",
                        short_label(id)
                    ),
                ));
            }
            if let Some(id) = node.groups.iter().find(|id| !self.groups.contains_key(*id)) {
                return Err(profile_error(
                    &site_label(node),
                    &format!(
                        "Group {:?} is missing. Update the site's group selection.",
                        short_label(id)
                    ),
                ));
            }
        }
        Ok(())
    }

    fn normalize_records(&mut self) {
        for node in &mut self.nodes {
            node.normalize_groups();
        }
        self.nodes.sort_unstable_by_key(|node| node.id);
        for (id, group) in &mut self.groups {
            let trimmed = group.name.trim();
            if trimmed.is_empty() {
                group.name.clone_from(id);
            } else if trimmed != group.name {
                group.name = trimmed.to_owned();
            }
        }
    }

    /// Unlike regular edits, a reviewed rebase can combine a deletion
    /// with an unchanged aim or remap an ID in the pending local draft.
    pub(crate) fn validate_review(&self) -> Result<(), OnlineError> {
        self.validate()?;
        let ids: HashSet<_> = self.nodes.iter().map(|node| node.id).collect();
        let check = |id| {
            if ids.contains(&id) {
                Ok(())
            } else {
                Err(OnlineError::InvalidProfile(format!(
                    "An antenna still aims at missing site #{id}. Keep the target or change the aim before applying."
                )))
            }
        };
        for node in &self.nodes {
            if let Some(id) = node.antenna_azimuth_target_id {
                check(id)?;
            }
        }
        for system in self.systems.values() {
            if let Some(id) = system.antenna_azimuth_target_id {
                check(id)?;
            }
        }
        Ok(())
    }

    fn validate_metadata_shape(&self) -> Result<(), OnlineError> {
        for system in self.systems.values() {
            let label = system_label(system);
            if !valid_label(&system.id) {
                return Err(profile_error(
                    &label,
                    "The radio system ID must contain 1 to 256 characters.",
                ));
            }
            validate_text(&label, "Radio system name", &system.name, MAX_LABEL_CHARS)?;
            validate_text(
                &label,
                "Equipment configuration ID",
                &system.equipment_configuration_id,
                MAX_LABEL_CHARS,
            )?;
            if system.noise_equivalent_bandwidth_hz <= 0.0 {
                return Err(profile_error(
                    &label,
                    "Noise bandwidth must be greater than zero.",
                ));
            }
            validate_antenna(
                &label,
                system.antenna_pattern.as_deref(),
                system.antenna_vertical_response.as_ref(),
            )?;
        }
        for group in self.groups.values() {
            if !valid_label(&group.id) || !valid_label(&group.name) {
                return Err(profile_error(
                    &format!("Group {:?}", short_label(&group.name)),
                    "The group name and ID must contain 1 to 256 characters.",
                ));
            }
        }
        Ok(())
    }
}

fn system_label(system: &SystemProfile) -> String {
    format!(
        "Radio system {:?}",
        short_label(if system.name.trim().is_empty() {
            &system.id
        } else {
            &system.name
        })
    )
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RowRevision {
    pub(crate) id: NodeId,
    pub(crate) revision: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) access: Access,
    pub(crate) epoch: String,
    pub(crate) metadata_revision: u64,
    pub(crate) next_node_id: NodeId,
    pub(crate) data: SharedData,
    pub(crate) revisions: Vec<RowRevision>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkVersion {
    epoch: String,
    metadata_revision: u64,
    revisions: Vec<RowRevision>,
}

impl NetworkVersion {
    pub(crate) fn differs_from_snapshot(&self, snapshot: &Snapshot) -> bool {
        self.epoch != snapshot.epoch
            || self.metadata_revision != snapshot.metadata_revision
            || rows_differ(&self.revisions, &snapshot.revisions)
    }
}

fn rows_differ(left: &[RowRevision], right: &[RowRevision]) -> bool {
    left != right && revisions_by_id(left).ok() != revisions_by_id(right).ok()
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveReply {
    pub(crate) rows: Vec<RowRevision>,
    pub(crate) metadata_revision: u64,
    pub(crate) next_node_id: NodeId,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveRequest {
    pub(crate) epoch: String,
    pub(crate) request_id: String,
    pub(crate) changes: Vec<NodeChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<MetadataChange>,
}

impl SaveRequest {
    pub(crate) fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.metadata.is_none()
    }

    pub(crate) fn prepare(self) -> Result<PreparedSave, OnlineError> {
        if self.is_empty() || !valid_request_id(&self.request_id) || !valid_epoch(&self.epoch) {
            return Err(OnlineError::InvalidInput);
        }
        let body = encode_request(&self)?;
        Ok(PreparedSave {
            request: self,
            body,
        })
    }

    pub(crate) fn describe_conflict(
        &self,
        error: OnlineError,
        baseline: &Snapshot,
        latest: &Snapshot,
    ) -> OnlineError {
        if latest.epoch != self.epoch {
            return OnlineError::StaleEpoch;
        }
        let Ok(revisions) = revisions_by_id(&latest.revisions) else {
            return error;
        };
        let mut sites = Vec::new();
        for change in &self.changes {
            match change {
                NodeChange::Create { node }
                    if error == OnlineError::NodeIdConflict && node.id < latest.next_node_id =>
                {
                    sites.push(site_label(node))
                }
                NodeChange::Update { node, revision }
                    if error == OnlineError::NodeConflict
                        && revisions.get(&node.id) != Some(revision) =>
                {
                    sites.push(site_label(node))
                }
                NodeChange::Delete { id, revision }
                    if error == OnlineError::NodeConflict
                        && revisions.get(id) != Some(revision) =>
                {
                    let label = baseline
                        .data
                        .nodes
                        .iter()
                        .find(|node| &node.id == id)
                        .map_or_else(|| format!("Site #{id}"), site_label);
                    sites.push(label);
                }
                _ => {}
            }
        }
        if sites.is_empty() {
            return error;
        }
        let remaining = sites.len().saturating_sub(5);
        sites.truncate(5);
        let mut message = format!("{error}\nAffected sites: {}", sites.join(", "));
        if remaining > 0 {
            use std::fmt::Write;
            let _ = write!(message, " and {remaining} more");
        }
        OnlineError::ConflictingNodes(message)
    }
}

pub(crate) struct PreparedSave {
    request: SaveRequest,
    // The host compares the raw request bytes when it looks up a save receipt.
    body: Vec<u8>,
}

impl PreparedSave {
    pub(crate) fn request(&self) -> &SaveRequest {
        &self.request
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NodeChange {
    Create {
        #[serde(serialize_with = "encode_node", deserialize_with = "decode_boxed_node")]
        node: Box<NodeProfile>,
    },
    Update {
        revision: u64,
        #[serde(serialize_with = "encode_node", deserialize_with = "decode_boxed_node")]
        node: Box<NodeProfile>,
    },
    Delete {
        id: NodeId,
        revision: u64,
    },
}

fn decode_boxed_node<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Box<NodeProfile>, D::Error> {
    decode_node(deserializer).map(Box::new)
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataChange {
    pub(crate) revision: u64,
    pub(crate) frequency_mhz: f64,
    #[serde(deserialize_with = "unique_catalog")]
    pub(crate) systems: HashMap<String, SystemProfile>,
    #[serde(deserialize_with = "unique_catalog")]
    pub(crate) groups: HashMap<String, NodeGroup>,
}

fn revisions_by_id(revisions: &[RowRevision]) -> Result<BTreeMap<NodeId, u64>, OnlineError> {
    let map: BTreeMap<_, _> = revisions.iter().map(|row| (row.id, row.revision)).collect();
    if map.len() != revisions.len() || revisions.iter().any(|row| !valid_revision(row.revision)) {
        return Err(OnlineError::InvalidResponse);
    }
    Ok(map)
}

impl Snapshot {
    pub(crate) fn differs_from(&self, other: &Self) -> bool {
        self.epoch != other.epoch
            || self.metadata_revision != other.metadata_revision
            || rows_differ(&self.revisions, &other.revisions)
    }

    fn sort_records(&mut self) {
        self.data.normalize_records();
        self.revisions.sort_unstable_by_key(|row| row.id);
    }

    fn validate(&self, requested_id: Option<&str>) -> Result<(), OnlineError> {
        self.data
            .validate()
            .and_then(|()| self.data.validate_metadata_shape())
            .and_then(|()| self.data.nodes.iter().try_for_each(validate_node_shape))
            .map_err(|error| match error {
                OnlineError::TooLarge => OnlineError::TooLarge,
                _ => OnlineError::InvalidResponse,
            })?;
        let revisions = revisions_by_id(&self.revisions)?;
        if !valid_uuid(&self.id)
            || requested_id.is_some_and(|id| id != self.id)
            || !valid_label(&self.title)
            || !valid_epoch(&self.epoch)
            || !valid_revision(self.metadata_revision)
            || self.next_node_id == 0
            || self.data.nodes.len() != revisions.len()
            || self.data.nodes.iter().any(|node| {
                (self.next_node_id != NodeId::MAX && node.id >= self.next_node_id)
                    || !revisions.contains_key(&node.id)
            })
        {
            return Err(OnlineError::InvalidResponse);
        }
        Ok(())
    }

    pub(crate) fn diff(
        &self,
        current: &SharedData,
        request_id: String,
    ) -> Result<SaveRequest, OnlineError> {
        current.validate()?;
        let prior: BTreeMap<_, _> = self.data.nodes.iter().map(|node| (node.id, node)).collect();
        let current_nodes: BTreeMap<_, _> =
            current.nodes.iter().map(|node| (node.id, node)).collect();
        let revisions = revisions_by_id(&self.revisions)?;
        let mut changes = Vec::new();
        for (&id, &node) in &current_nodes {
            let before = prior.get(&id).copied();
            if before == Some(node) {
                continue;
            }
            validate_outgoing_node(node)?;
            if let Some(target) = node.antenna_azimuth_target_id
                && before.and_then(|node| node.antenna_azimuth_target_id) != Some(target)
                && !current_nodes.contains_key(&target)
            {
                return Err(profile_error(
                    &site_label(node),
                    &format!(
                        "The antenna aims at missing site #{target}. Select an available target or clear the aim lock."
                    ),
                ));
            }
            if before.is_some() {
                let revision = *revisions.get(&id).ok_or(OnlineError::InvalidResponse)?;
                changes.push(NodeChange::Update {
                    revision,
                    node: Box::new(node.clone()),
                });
            } else {
                if id < self.next_node_id
                    || id == NodeId::MAX
                    || id.saturating_sub(self.next_node_id) > MAX_CREATE_GAP
                {
                    return Err(profile_error(
                        &site_label(node),
                        "The site ID is outside the range available for this save. Save a local copy, then refresh before adding the site again.",
                    ));
                }
                changes.push(NodeChange::Create {
                    node: Box::new(node.clone()),
                });
            }
        }
        for id in prior.keys().filter(|id| !current_nodes.contains_key(id)) {
            let revision = *revisions.get(id).ok_or(OnlineError::InvalidResponse)?;
            changes.push(NodeChange::Delete { id: *id, revision });
        }
        if changes.len() > MAX_CHANGES {
            return Err(OnlineError::TooLarge);
        }
        let metadata = (self.data.frequency_mhz != current.frequency_mhz
            || self.data.systems != current.systems
            || self.data.groups != current.groups)
            .then(|| MetadataChange {
                revision: self.metadata_revision,
                frequency_mhz: current.frequency_mhz,
                systems: current.systems.clone(),
                groups: current.groups.clone(),
            });
        if !self.access.can_manage() && metadata.is_some() {
            return Err(OnlineError::ReadOnly);
        }
        if self.access == Access::View && !changes.is_empty() {
            return Err(OnlineError::ReadOnly);
        }
        if metadata.is_some() {
            current.validate_metadata_shape()?;
            for (id, system) in &current.systems {
                if let Some(target) = system.antenna_azimuth_target_id
                    && self
                        .data
                        .systems
                        .get(id)
                        .and_then(|system| system.antenna_azimuth_target_id)
                        != Some(target)
                    && !current_nodes.contains_key(&target)
                {
                    return Err(profile_error(
                        &system_label(system),
                        &format!(
                            "The antenna aims at missing site #{target}. Select an available target or clear the aim lock."
                        ),
                    ));
                }
            }
        }
        Ok(SaveRequest {
            epoch: self.epoch.clone(),
            request_id,
            changes,
            metadata,
        })
    }

    /// Acknowledges the saved draft only. Unrelated rows may have changed on
    /// the host, and any new live edits remain outside this baseline.
    pub(crate) fn apply_save(
        &mut self,
        request: &SaveRequest,
        reply: SaveReply,
    ) -> Result<(), OnlineError> {
        if request.epoch != self.epoch
            || reply.next_node_id < self.next_node_id
            || reply.metadata_revision < self.metadata_revision
            || !valid_revision(reply.metadata_revision)
        {
            return Err(OnlineError::InvalidResponse);
        }
        let mut acknowledged = revisions_by_id(&reply.rows)?;
        let mut revisions = revisions_by_id(&self.revisions)?;
        let mut nodes: BTreeMap<_, _> = self
            .data
            .nodes
            .iter()
            .cloned()
            .map(|node| (node.id, node))
            .collect();
        for change in &request.changes {
            match change {
                NodeChange::Create { node } => {
                    let revision = acknowledged
                        .remove(&node.id)
                        .ok_or(OnlineError::InvalidResponse)?;
                    if revisions.insert(node.id, revision).is_some()
                        || node.id >= reply.next_node_id
                    {
                        return Err(OnlineError::InvalidResponse);
                    }
                    nodes.insert(node.id, node.as_ref().clone());
                }
                NodeChange::Update { node, revision } => {
                    let latest = acknowledged
                        .remove(&node.id)
                        .ok_or(OnlineError::InvalidResponse)?;
                    if latest <= *revision || revisions.insert(node.id, latest) != Some(*revision) {
                        return Err(OnlineError::InvalidResponse);
                    }
                    nodes.insert(node.id, node.as_ref().clone());
                }
                NodeChange::Delete { id, revision } => {
                    if revisions.remove(id) != Some(*revision) {
                        return Err(OnlineError::InvalidResponse);
                    }
                    nodes.remove(id);
                }
            }
        }
        if !acknowledged.is_empty() {
            return Err(OnlineError::InvalidResponse);
        }
        if let Some(metadata) = &request.metadata {
            if metadata.revision != self.metadata_revision
                || reply.metadata_revision <= metadata.revision
            {
                return Err(OnlineError::InvalidResponse);
            }
            self.metadata_revision = reply.metadata_revision;
            self.data.frequency_mhz = metadata.frequency_mhz;
            self.data.systems = metadata.systems.clone();
            self.data.groups = metadata.groups.clone();
        }
        self.data.nodes = nodes.into_values().collect();
        self.revisions = revisions
            .into_iter()
            .map(|(id, revision)| RowRevision { id, revision })
            .collect();
        self.next_node_id = reply.next_node_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "b26a49db-2f78-46f1-af92-822b530a421b";
    const TOKEN: &str = "bd08d6c3d6d9c75c3e0015d59a97b0cc10c071ef25dafbb3d07aee3285c2c10a";

    #[test]
    fn host_version_detects_deleted_and_added_sites_and_ignores_row_order() {
        let mut baseline = Snapshot {
            id: ID.into(),
            title: "Tower sites".into(),
            access: Access::Edit,
            epoch: "cc".repeat(32),
            metadata_revision: 3,
            next_node_id: 4,
            data: SharedData {
                frequency_mhz: 915.0,
                systems: Default::default(),
                groups: Default::default(),
                nodes: vec![],
            },
            revisions: vec![
                RowRevision { id: 1, revision: 5 },
                RowRevision { id: 2, revision: 8 },
            ],
        };
        let mut host = NetworkVersion {
            epoch: baseline.epoch.clone(),
            metadata_revision: baseline.metadata_revision,
            revisions: baseline.revisions.clone(),
        };
        host.revisions.reverse();
        assert!(!host.differs_from_snapshot(&baseline));
        host.revisions.pop();
        assert!(host.differs_from_snapshot(&baseline));
        host.revisions.push(RowRevision { id: 3, revision: 5 });
        assert!(host.differs_from_snapshot(&baseline));
        baseline.revisions[0].id = 3;
        assert!(!host.differs_from_snapshot(&baseline));
        host.metadata_revision += 1;
        assert!(host.differs_from_snapshot(&baseline));
        host.metadata_revision = baseline.metadata_revision;
        host.epoch = "aa".repeat(32);
        assert!(host.differs_from_snapshot(&baseline));
    }

    #[test]
    fn links_require_canonical_https_and_keep_capabilities_out_of_debug() {
        let url = format!("https://example.org/v1/networks/{ID}#{TOKEN}");
        let link = ShareLink::parse(&url).unwrap();
        assert_eq!(link.host(), "example.org");
        assert_eq!(link.id(), ID);
        assert_eq!(link.format_for_copy(), url);
        assert!(!format!("{link:?}").contains(TOKEN));
        for malformed in [
            url.replace("https://", "http://"),
            url.replace("example.org", "example.org@evil.example"),
            url.replace("example.org", "EXAMPLE.ORG"),
            url.replace("/v1/", "/other/../v1/"),
            url.replace("#", "?token=hidden#"),
            url.replace(ID, &ID.to_uppercase()),
            url.replace(TOKEN, "invalid"),
            format!("{url}/"),
        ] {
            let error = ShareLink::parse(&malformed).unwrap_err();
            assert!(!format!("{error}").contains(TOKEN));
        }
    }

    #[test]
    fn a_link_never_authorizes_another_network_or_uses_a_url_token() {
        let link = ShareLink::from_parts("https://example.org", ID, TOKEN).unwrap();
        let client = OnlineClient::for_link(&link).unwrap();
        let target = client.network_url(ID, None).unwrap();
        assert_eq!(
            target.as_str(),
            format!("https://example.org/v1/networks/{ID}")
        );
        assert_eq!(client.origin(), "https://example.org");
        assert!(client.authorization.is_sensitive());
        assert!(!format!("{client:?}").contains(TOKEN));
        assert_eq!(
            client
                .request::<Empty>(
                    Method::GET,
                    Url::parse("https://unapproved.example/v1/networks").unwrap(),
                    None,
                )
                .err(),
            Some(OnlineError::InvalidInput),
        );
        assert!(
            client
                .network_url("b26a49db-2f78-46f1-af92-822b530a421a", None)
                .is_err()
        );
        assert!(OnlineClient::for_publisher("https://example.org/path", TOKEN).is_err());
        assert!(OnlineClient::for_publisher("http://example.org", TOKEN).is_err());
    }

    #[test]
    fn authenticated_requests_leave_redirects_unfollowed_and_hide_server_errors() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = first.local_addr().unwrap();
        let destination = second.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = first.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let headers = BufReader::new(&mut stream)
                .lines()
                .take_while(|line| line.as_ref().is_ok_and(|line| !line.is_empty()))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(headers.iter().any(|header| {
                header.eq_ignore_ascii_case(&format!("authorization: Bearer {TOKEN}"))
            }));
            assert!(headers.iter().any(|header| {
                header.eq_ignore_ascii_case(concat!(
                    "user-agent: RidgeCast/",
                    env!("CARGO_PKG_VERSION")
                ))
            }));
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{destination}/leak\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOKEN}", TOKEN.len()).unwrap();
        });
        let http = http_client_builder().build().unwrap();
        let response = http
            .get(format!("http://{source}/test"))
            .bearer_auth(TOKEN)
            .send()
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        let error =
            decode_response::<serde_json::Value>(response, Instant::now() + REQUEST_TIMEOUT)
                .unwrap_err();
        assert_eq!(error, OnlineError::Redirect);
        assert!(!format!("{error}").contains(TOKEN));
        second.set_nonblocking(true).unwrap();
        assert_eq!(
            second.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        worker.join().unwrap();
    }

    #[test]
    fn body_reader_bounds_streams_and_statuses_are_safe() {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        assert_eq!(
            read_json_limited::<String>(b"\"abc\"".as_slice(), 5, deadline).unwrap(),
            "abc"
        );
        assert_eq!(
            read_json_limited::<String>(b"\"abc\"".as_slice(), 4, deadline),
            Err(OnlineError::TooLarge)
        );
        assert_eq!(
            read_json_limited::<String>(b"\"abc\"".as_slice(), 5, Instant::now()),
            Err(OnlineError::Timeout)
        );
        let error =
            read_json_limited::<String>(TOKEN.as_bytes(), TOKEN.len(), deadline).unwrap_err();
        assert_eq!(error, OnlineError::InvalidResponse);
        assert!(!format!("{error}").contains(TOKEN));
        assert!(OnlineError::ExpiredRequest.is_ambiguous());
        assert!(OnlineError::ResponseTooLarge.is_ambiguous());
        assert!(!OnlineError::Maintenance.is_ambiguous());
        assert!(OnlineError::Denied.is_access_denied());
        assert!(!OnlineError::ReadOnly.is_access_denied());
    }

    #[test]
    fn provider_blocks_are_distinct_from_api_denials_and_conflicts() {
        for status in [StatusCode::FORBIDDEN, StatusCode::UNAUTHORIZED] {
            assert_eq!(response_error(status, None), OnlineError::HostBlocked);
        }
        assert_eq!(
            response_error(StatusCode::FORBIDDEN, Some("forbidden")),
            OnlineError::ReadOnly
        );
        assert_eq!(
            response_error(StatusCode::UNAUTHORIZED, Some("access_denied")),
            OnlineError::Denied
        );
        for (code, error) in [
            ("stale_epoch", OnlineError::StaleEpoch),
            ("metadata_conflict", OnlineError::MetadataConflict),
            ("node_conflict", OnlineError::NodeConflict),
            ("node_id_conflict", OnlineError::NodeIdConflict),
            ("invalid_reference", OnlineError::InvalidReference),
            ("request_conflict", OnlineError::RequestConflict),
        ] {
            assert_eq!(response_error(StatusCode::CONFLICT, Some(code)), error);
        }
    }

    #[test]
    fn wire_projection_preserves_attributes_and_excludes_coverage_settings() {
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            lat: 45.0,
            lon: -122.0,
            attributes: BTreeMap::from([
                ("Site code".into(), "0012".into()),
                ("notes".into(), "  café\nfalse".into()),
            ]),
            coverage_range_m: Some(1200.0),
            ..NodeProfile::default()
        });
        let data = SharedData::capture(&state).unwrap();
        let wire = serde_json::to_string(&data).unwrap();
        assert!(!wire.contains("coverage_range_m"));
        assert!(!wire.contains("range_circles"));
        assert!(!wire.contains("vector_overlays"));
        assert_eq!(serde_json::from_str::<SharedData>(&wire).unwrap(), data);
        let duplicate = wire.replace(
            "\"Site code\":\"0012\"",
            "\"Site code\":\"0012\",\"Site code\":\"different\"",
        );
        assert!(serde_json::from_str::<SharedData>(&duplicate).is_err());
        state.nodes[0].tx_power_dbm = Some(f64::NAN);
        assert!(SharedData::capture(&state).is_err());
        state.nodes[0].tx_power_dbm = None;
        state.nodes[0]
            .attributes
            .insert("oversized".into(), "a".repeat(MAX_NODE_BYTES as usize));
        let error = validate_outgoing_node(&state.nodes[0])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Site #1") && error.contains("32 KiB"),
            "{error}"
        );
    }

    #[test]
    fn publication_copies_legacy_builtins_and_preserves_stored_azimuth() {
        let builtin = SystemProfile::builtin_catalog().first().unwrap();
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.systems.clear();
        state.nodes.push(NodeProfile {
            id: 1,
            name: "Hill".into(),
            system_id: Some(builtin.id.clone()),
            antenna_azimuth_deg: Some(145.0),
            antenna_azimuth_target_id: Some(99),
            ..Default::default()
        });
        let system = SystemProfile {
            id: "custom".into(),
            antenna_azimuth_deg: 180.0,
            antenna_azimuth_target_id: Some(99),
            ..Default::default()
        };
        state.systems.insert(system.id.clone(), system);
        let data = SharedData::capture_for_publication(&state).unwrap();
        assert_eq!(data.systems.get(&builtin.id), Some(builtin));
        assert_eq!(data.nodes[0].antenna_azimuth_deg, Some(145.0));
        assert_eq!(data.nodes[0].antenna_azimuth_target_id, None);
        assert_eq!(data.systems["custom"].antenna_azimuth_deg, 180.0);
        assert_eq!(data.systems["custom"].antenna_azimuth_target_id, None);
        assert_eq!(state.nodes[0].antenna_azimuth_target_id, Some(99));
        assert!(!state.systems.contains_key(&builtin.id));
        OnlineClient::prepare_publication("Hill", &data).unwrap();

        state.nodes[0].system_id = Some("missing-system".into());
        let data = SharedData::capture_for_publication(&state).unwrap();
        let error = OnlineClient::prepare_publication("Hill", &data)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Hill") && error.contains("missing-system"),
            "{error}"
        );
    }

    #[test]
    fn publisher_save_checks_new_system_aim_locks_and_captures_exact_retry_body() {
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            ..Default::default()
        });
        state.systems.insert(
            "custom".into(),
            SystemProfile {
                id: "custom".into(),
                name: "Hill radio".into(),
                antenna_azimuth_target_id: Some(1),
                ..Default::default()
            },
        );
        let snapshot = Snapshot {
            id: ID.into(),
            title: "Hills".into(),
            access: Access::Publisher,
            epoch: "epoch".into(),
            metadata_revision: 3,
            next_node_id: 2,
            data: SharedData::capture(&state).unwrap(),
            revisions: vec![RowRevision { id: 1, revision: 4 }],
        };
        let system = state.systems.get_mut("custom").unwrap();
        system.antenna_azimuth_target_id = Some(99);
        let data = SharedData::capture(&state).unwrap();
        let error = snapshot
            .diff(&data, new_request_id().unwrap())
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("Hill radio") && error.contains("#99"),
            "{error}"
        );

        state
            .systems
            .get_mut("custom")
            .unwrap()
            .antenna_azimuth_target_id = Some(1);
        state.nodes.clear();
        state.frequency_mhz = 437.0;
        let data = SharedData::capture(&state).unwrap();
        let prepared = snapshot
            .diff(&data, new_request_id().unwrap())
            .unwrap()
            .prepare()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&prepared.body).unwrap()["metadata"]["frequency_mhz"],
            437.0
        );
        let mut latest = snapshot.clone();
        latest.revisions[0].revision += 1;
        let conflict =
            prepared
                .request
                .describe_conflict(OnlineError::NodeConflict, &snapshot, &latest);
        assert!(conflict.to_string().contains("Affected sites: Site #1"));
    }

    #[test]
    fn snapshot_rejects_oversized_display_names_from_an_incompatible_host() {
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            name: "😀".repeat(129),
            ..Default::default()
        });
        let data = SharedData::capture(&state).unwrap();
        let mut snapshot = Snapshot {
            id: ID.into(),
            title: "Sites".into(),
            access: Access::View,
            epoch: "epoch".into(),
            metadata_revision: 1,
            next_node_id: 2,
            data,
            revisions: vec![RowRevision { id: 1, revision: 1 }],
        };
        assert_eq!(
            snapshot.validate(Some(ID)),
            Err(OnlineError::InvalidResponse)
        );
        snapshot.data.nodes[0].name = "😀".repeat(128);
        snapshot.validate(Some(ID)).unwrap();
    }

    #[test]
    fn shared_radio_settings_round_trip_and_reject_invalid_access_codes() {
        use crate::graph::repeater::{Access, Repeater};
        let repeater = Repeater {
            output_hz: 145_500_000,
            input_hz: 144_900_000,
            access: Access::Dcs(23),
        };
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(NodeProfile {
            id: 1,
            repeater: Some(repeater),
            system_id: Some("custom".into()),
            ..Default::default()
        });
        state.systems.insert(
            "custom".into(),
            SystemProfile {
                id: "custom".into(),
                lora: Some(crate::graph::lora::LoRaPhy::MESHCORE),
                calibration: Some(crate::graph::models::CalibrationDb::try_from(-7.).unwrap()),
                ..Default::default()
            },
        );
        let mut value = serde_json::to_value(SharedData::capture(&state).unwrap()).unwrap();
        let copy: SharedData = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(copy.nodes[0].repeater, Some(repeater));
        assert_eq!(copy.systems["custom"], state.systems["custom"]);
        value["nodes"][0]["repeater"]["access"]["Dcs"] = serde_json::json!(98);
        assert!(serde_json::from_value::<SharedData>(value).is_err());
    }

    #[test]
    fn an_accepted_sparse_row_near_the_wire_limit_can_be_opened_and_edited() {
        let note = "x".repeat(MAX_NODE_BYTES as usize - 100);
        let wire = format!(r#"{{"id":1,"lat":45,"lon":-122,"attributes":{{"notes":"{note}"}}}}"#);
        #[derive(Deserialize)]
        struct Wire(#[serde(deserialize_with = "decode_node")] NodeProfile);
        let Wire(node) = serde_json::from_str(&wire).unwrap();
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes.push(node);
        let data = SharedData::capture(&state).unwrap();
        let mut snapshot = Snapshot {
            id: ID.into(),
            title: "Sparse network".into(),
            access: Access::Edit,
            epoch: "test-epoch".into(),
            metadata_revision: 1,
            next_node_id: 2,
            data,
            revisions: vec![RowRevision { id: 1, revision: 7 }],
        };
        snapshot.validate(Some(ID)).unwrap();
        snapshot.sort_records();
        state.nodes[0].name = "New name".into();
        let current = SharedData::capture(&state).unwrap();
        let request = snapshot.diff(&current, new_request_id().unwrap()).unwrap();
        let json = serde_json::to_value(request).unwrap();
        let profile = &json["changes"][0]["node"];
        assert_eq!(profile["name"], "New name");
        assert_eq!(profile["attributes"]["notes"], note);
        assert!(profile.get("system_id").is_none());
        assert!(profile.get("enabled").is_none());
        assert!(serde_json::to_vec(profile).unwrap().len() <= MAX_NODE_BYTES as usize);
    }

    #[test]
    fn conflict_diff_uses_only_the_expected_revisions_of_changed_rows() {
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.nodes = (1..=3)
            .map(|id| NodeProfile {
                id,
                ..NodeProfile::default()
            })
            .collect();
        let mut snapshot = Snapshot {
            id: ID.into(),
            title: "Links".into(),
            access: Access::Edit,
            epoch: "test-epoch".into(),
            metadata_revision: 8,
            next_node_id: 4,
            data: SharedData::capture(&state).unwrap(),
            revisions: vec![
                RowRevision { id: 1, revision: 5 },
                RowRevision { id: 2, revision: 6 },
                RowRevision { id: 3, revision: 7 },
            ],
        };
        state.nodes[0]
            .attributes
            .insert("Site code".into(), "0012".into());
        state.nodes[1].coverage_range_m = Some(1200.0);
        state.nodes[2].id = 4;
        let current = SharedData::capture(&state).unwrap();
        let request = snapshot.diff(&current, new_request_id().unwrap()).unwrap();
        assert_eq!(request.changes.len(), 3);
        assert!(request.metadata.is_none());
        let changes = serde_json::to_value(&request.changes).unwrap();
        assert_eq!(changes[0]["revision"], 5);
        assert_eq!(changes[2]["id"], 3);
        assert_eq!(changes[2]["revision"], 7);
        assert!(
            snapshot
                .apply_save(
                    &request,
                    SaveReply {
                        rows: vec![RowRevision { id: 1, revision: 6 }],
                        metadata_revision: 8,
                        next_node_id: 5,
                    }
                )
                .is_err()
        );
        assert_eq!(snapshot.revisions[0].revision, 5);
        snapshot
            .apply_save(
                &request,
                SaveReply {
                    rows: vec![
                        RowRevision { id: 1, revision: 6 },
                        RowRevision { id: 4, revision: 1 },
                    ],
                    metadata_revision: 8,
                    next_node_id: 5,
                },
            )
            .unwrap();
        assert!(
            snapshot
                .diff(&current, new_request_id().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn network_admin_is_distinct_from_host_publisher_on_the_wire() {
        let access: Access = serde_json::from_str(r#""admin""#).unwrap();
        assert_eq!(serde_json::to_string(&access).unwrap(), r#""admin""#);
        assert_ne!(access, Access::Publisher);
    }

    #[test]
    fn creation_replies_distinguish_older_hosts_conflicts_and_success() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let http = http_client_builder().build().unwrap();
        for (status, body, expected) in [
            (200, "{}", Ok(())),
            (200, "[]", Err(OnlineError::InvalidResponse)),
            (201, "{}", Err(OnlineError::InvalidResponse)),
            (
                404,
                r#"{"error":"not_found"}"#,
                Err(OnlineError::HostUpdateRequired),
            ),
            (
                405,
                r#"{"error":"method_not_allowed"}"#,
                Err(OnlineError::HostUpdateRequired),
            ),
            (
                409,
                r#"{"error":"create_conflict"}"#,
                Err(OnlineError::CreateConflict),
            ),
            (
                409,
                r#"{"error":"network_unpublished"}"#,
                Err(OnlineError::NetworkUnpublished),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                for line in BufReader::new(&mut stream).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let response = http
                .post(format!("http://{address}/v1/networks/create"))
                .send()
                .unwrap();
            assert_eq!(
                decode_creation_response(response, Instant::now() + REQUEST_TIMEOUT),
                expected
            );
            worker.join().unwrap();
        }
    }

    #[test]
    fn admin_clients_never_authenticate_to_another_network_or_host() {
        let owner = OwnerFile::new("https://example.org", "Sites").unwrap();
        let admin = OnlineClient::for_admin(&owner).unwrap();
        assert!(admin.authorization.is_sensitive());
        assert!(!format!("{admin:?}").contains("rcadm_"));
        assert!(admin.network_url(owner.id(), Some("/invites")).is_ok());
        assert_eq!(admin.open(ID).unwrap_err(), OnlineError::InvalidInput);
        assert_eq!(
            admin.list_invites(ID).unwrap_err(),
            OnlineError::InvalidInput
        );
        assert_eq!(admin.delete_network(ID), Err(OnlineError::InvalidInput));
        assert_eq!(admin.list_networks().unwrap_err(), OnlineError::ReadOnly);
        assert_eq!(
            admin.publish_prepared(Vec::new()).unwrap_err(),
            OnlineError::ReadOnly
        );
        assert_eq!(admin.create_owned(&owner), Err(OnlineError::ReadOnly));
        assert!(admin.invite_link(owner.id(), TOKEN).is_ok());
        assert_eq!(
            admin.invite_link(ID, TOKEN).unwrap_err(),
            OnlineError::InvalidInput
        );
        for invalid in [
            format!("https://unapproved.example{NETWORKS_PATH}/{}", owner.id()),
            format!("https://example.org{NETWORKS_PATH}/{ID}"),
            format!(
                "https://example.org{NETWORKS_PATH}/{}/invites/../..",
                owner.id()
            ),
            format!("https://example.org{NETWORKS_PATH}/create"),
        ] {
            assert_eq!(
                admin
                    .request::<Empty>(Method::GET, Url::parse(&invalid).unwrap(), None)
                    .err(),
                Some(OnlineError::InvalidInput)
            );
        }
        let publisher = OnlineClient::for_publisher("https://other.example", TOKEN).unwrap();
        assert_eq!(
            publisher.create_owned(&owner),
            Err(OnlineError::InvalidInput)
        );
    }

    #[test]
    fn blank_invitation_names_and_guest_only_roles_use_the_existing_wire_shape() {
        let body = prepare_invite("  \t\n", Access::Edit, 7).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"label": "", "access": "edit", "days": 7})
        );
        assert_eq!(
            prepare_invite("", Access::Admin, 7),
            Err(OnlineError::InvalidInput)
        );
        assert_eq!(
            prepare_invite("", Access::Publisher, 7),
            Err(OnlineError::InvalidInput)
        );
        assert_eq!(
            prepare_invite("", Access::View, 0),
            Err(OnlineError::InvalidInput)
        );
    }
}
