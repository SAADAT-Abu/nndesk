//! HTTP/JSON client for the self-hosted `nndesk-server` (strictly aligned with the
//! `nndesk-server/docs/api.md` v1 contract):
//! fully wraps every `/api/v1/*` endpoint, the controlled host (`host`) and pure controller
//! (`controller`) role declarations,
//! unified user-facing error unwrapping and timeout control, strictly forbidding fake responses or
//! leaking plaintext credentials.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use super::server_errors::{ServerRequestError, parse_server_error};
use nndesk_domain::{DeviceOs, RegistrationError};
use reqwest::{
    Client, Method,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};

const DEFAULT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(6);

/// A single STUN observation site of NAT discovery v2.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StunSiteDiscovery {
    #[serde(default)]
    pub id: String,
    pub host: String,
    #[serde(default)]
    pub ports: [u16; 2],
    #[serde(default)]
    pub supports_rfc5780: bool,
}

/// A NAT discovery v2 QAD endpoint bound to a specific relay URL.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QadEndpointDiscovery {
    pub relay_url: String,
    pub host: String,
    pub port: u16,
}

/// The optional `nat_discovery` v2 extension of `GET /api/v1/health`; when missing on old servers
/// it falls back to the legacy fields.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NatDiscovery {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub stun_sites: Vec<StunSiteDiscovery>,
    #[serde(default)]
    pub qad: Vec<QadEndpointDiscovery>,
}

impl NatDiscovery {
    /// Only the confirmed contract version 2 is accepted; unknown versions are treated as missing
    /// and fall back to the legacy fields.
    pub const fn is_v2(&self) -> bool {
        self.version == 2
    }

    /// Returns the QAD endpoint matching the given relay URL (ignoring trailing slashes and case
    /// differences).
    pub fn qad_for_relay(&self, relay_url: &str) -> Option<&QadEndpointDiscovery> {
        if !self.is_v2() {
            return None;
        }
        let target = relay_url.trim().trim_end_matches('/');
        self.qad.iter().find(|entry| {
            entry
                .relay_url
                .trim()
                .trim_end_matches('/')
                .eq_ignore_ascii_case(target)
        })
    }
}

/// Response body of `GET /api/v1/health`.
#[derive(Clone, Debug, Deserialize)]
pub struct ServerHealthResponse {
    pub status: String,
    pub version: String,
    pub relay_url: Option<String>,
    pub embedded_relay_enabled: bool,
    pub registration_mode: String,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub nat_discovery: Option<NatDiscovery>,
}

impl ServerHealthResponse {
    /// Resolves this health response's effective QAD UDP port for the given relay URL: v2 qad
    /// first, then the legacy `relay_quic_port`.
    pub fn effective_qad_port_for(&self, relay_url: &str) -> Option<u16> {
        self.nat_discovery
            .as_ref()
            .and_then(|discovery| discovery.qad_for_relay(relay_url))
            .map(|entry| entry.port)
            .or(self.relay_quic_port)
    }
}

/// Writes the STUN sites the server advertises (v2 first, legacy as fallback) into the relay hint;
/// the semantics are decoupled from the transport layer.
pub fn collect_stun_sites_for_hint(
    health: &ServerHealthResponse,
    relay_url: Option<&str>,
) -> Vec<(String, [u16; 2])> {
    let mut sites = Vec::new();
    if let Some(discovery) = &health.nat_discovery
        && discovery.is_v2()
    {
        for site in discovery.stun_sites.iter().take(8) {
            let host = site.host.trim();
            if !host.is_empty() && site.ports.iter().any(|port| *port != 0) {
                sites.push((host.to_owned(), site.ports));
            }
        }
    }
    if sites.is_empty()
        && let Some(ports) = health.relay_stun_ports
        && let Some(url) = relay_url
        && let Ok(parsed) = RelayHostOnly::parse(url)
    {
        sites.push((parsed, ports));
    }
    sites
}

/// Only extracts the relay URL host, without adding extra dependencies on the HTTP client.
struct RelayHostOnly;

impl RelayHostOnly {
    fn parse(url: &str) -> Result<String, ()> {
        let trimmed = url.trim();
        let without_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .ok_or(())?;
        let authority = without_scheme.split('/').next().ok_or(())?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = if host.starts_with('[') {
            host.split(']').next().ok_or(())?.trim_start_matches('[')
        } else {
            host.split(':').next().unwrap_or(host)
        };
        if host.is_empty() {
            Err(())
        } else {
            Ok(host.to_owned())
        }
    }
}

/// Parses the PEM certificate chain the server advertises into a list of X.509 DER bytes, for
/// `CustomRelayHint` QAD certificate pinning (skipping malformed blocks, never panicking).
pub fn parse_pem_certs_to_der(pem: Option<&str>) -> Vec<Vec<u8>> {
    let Some(raw) = pem.map(str::trim).filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    CertificateDer::pem_slice_iter(raw.as_bytes())
        .filter_map(Result::ok)
        .map(|cert| cert.as_ref().to_vec())
        .collect()
}

/// Condensed user summary returned by account login/registration.
#[derive(Clone, Debug, Deserialize)]
pub struct ServerUserView {
    pub id: String,
    pub username: String,
}

/// Success response body of `POST /api/v1/auth/{register,login}`.
#[derive(Clone, Debug, Deserialize)]
pub struct ServerAuthResponse {
    pub token: String,
    pub expires_at: String,
    pub user: ServerUserView,
}

/// Response body of `GET /api/v1/auth/me`.
#[derive(Clone, Debug, Deserialize)]
pub struct ServerMeResponse {
    pub id: String,
    pub username: String,
    pub device_count: u64,
    #[serde(default)]
    pub controller_count: u64,
}

/// A single server-side device view (shared by `POST /devices/register`, `heartbeat`,
/// `GET /devices` and `PATCH`).
#[derive(Clone, Debug, Deserialize)]
pub struct ServerDeviceView {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(default)]
    pub role: Option<String>,
    pub favorite: bool,
    pub wol_mac: Option<String>,
    pub wol_broadcast: Option<String>,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    pub last_seen_at: String,
    pub online: bool,
}

/// Response body of `GET /api/v1/devices`:
/// - `devices`: the list of controlled desktop hosts under the current account (`role = "host"`);
/// - `controller_endpoint_ids`: the list of registered mobile or pure controller desktop node IDs
///   under the current account,
///   using `#[serde(default)]` to stay 100% backwards compatible with older self-hosted servers
///   that do not return the field.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerDevicesListResponse {
    #[serde(default)]
    pub devices: Vec<ServerDeviceView>,
    #[serde(default)]
    pub controller_endpoint_ids: Vec<String>,
}

/// Request body of `POST /api/v1/devices/register`:
/// - when `role` is `None` the server registers it as a desktop controlled host (`"host"`) by
///   default; in delegated service mode the desktop controller passes `Some("controller")`
///   explicitly;
/// - when `favorite` is `None` the field is omitted, so the favorite state already saved in the
///   cloud is not overwritten.
#[derive(Clone, Debug, Serialize)]
pub struct RegisterDeviceRequest {
    pub endpoint_id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// Request body of `POST /api/v1/devices/heartbeat`.
#[derive(Clone, Debug, Serialize)]
pub struct HeartbeatDeviceRequest {
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// Request body of `PATCH /api/v1/devices/{endpoint_id}` (serializing only the fields to update).
#[derive(Clone, Debug, Default, Serialize)]
pub struct PatchDeviceRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
}

#[derive(Serialize)]
struct AuthRequest<'a> {
    username: &'a str,
    password: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invite_code: Option<&'a str>,
}

/// Async HTTP client for the self-hosted `nndesk-server` (reusing the internal connection pool and
/// TLS config).
#[derive(Clone)]
pub struct ServerApiClient {
    http: Client,
}

impl ServerApiClient {
    /// Creates an HTTP client with fast connect and request timeouts (making sure the process has
    /// the `ring` rustls crypto provider installed).
    pub fn new() -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = Client::builder()
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|err| format!("Failed to initialize the HTTP client: {err}"))?;
        Ok(Self { http })
    }

    /// Normalizes and validates the server base URL (allowing only `http://` or `https://`,
    /// stripping trailing slashes automatically).
    pub fn normalize_base_url(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(
                "Enter the self-hosted server address first (for example https://desk.example.com)"
                    .to_owned(),
            );
        }
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err("The server address must start with http:// or https://".to_owned());
        }
        Ok(trimmed.to_owned())
    }

    /// Probes `GET /api/v1/health`, returning the health info and the measured round trip time in
    /// milliseconds.
    pub async fn health(&self, server_url: &str) -> Result<(ServerHealthResponse, u32), String> {
        let base = Self::normalize_base_url(server_url)?;
        let started = Instant::now();
        let resp: ServerHealthResponse = self
            .send_json::<(), _>(Method::GET, &format!("{base}/api/v1/health"), None, None)
            .await?;
        let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        Ok((resp, latency_ms))
    }

    /// Calls `POST /api/v1/auth/register` to register a new account and return the session token.
    pub async fn register(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<ServerAuthResponse, RegistrationError> {
        let base = Self::normalize_base_url(server_url).map_err(RegistrationError::other)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
            invite_code: invite_code.map(str::trim).filter(|s| !s.is_empty()),
        };
        self.send_json_detailed(
            Method::POST,
            &format!("{base}/api/v1/auth/register"),
            None,
            Some(&body),
        )
        .await
        .map_err(|err| {
            RegistrationError::new(
                err.registration_kind.unwrap_or_default(),
                err.message,
                err.retry_after_secs,
            )
        })
    }

    /// Calls `POST /api/v1/auth/login` to log in and get the session token.
    pub async fn login(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<ServerAuthResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        let body = AuthRequest {
            username: username.trim(),
            password,
            invite_code: None,
        };
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/auth/login"),
            None,
            Some(&body),
        )
        .await
    }

    /// Calls `POST /api/v1/auth/logout` to revoke the current Bearer token.
    pub async fn logout(&self, server_url: &str, token: &str) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::POST,
                &format!("{base}/api/v1/auth/logout"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// Calls `GET /api/v1/auth/me` to check the current token is valid and get the account summary.
    pub async fn me(&self, server_url: &str, token: &str) -> Result<ServerMeResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/auth/me"),
            Some(token),
            None,
        )
        .await
    }

    /// Calls `POST /api/v1/devices/register` to idempotently bind/refresh this device.
    pub async fn register_device(
        &self,
        server_url: &str,
        token: &str,
        req: &RegisterDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/register"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// Calls `POST /api/v1/devices/heartbeat` to renew this device's online state and report the
    /// latest reachable addresses.
    pub async fn heartbeat_device(
        &self,
        server_url: &str,
        token: &str,
        req: &HeartbeatDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::POST,
            &format!("{base}/api/v1/devices/heartbeat"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// Calls `GET /api/v1/devices` to fetch the controlled host list under the current account
    /// (with the live `online` flag) and the same-account controller allowlist.
    pub async fn list_devices(
        &self,
        server_url: &str,
        token: &str,
    ) -> Result<ServerDevicesListResponse, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json::<(), _>(
            Method::GET,
            &format!("{base}/api/v1/devices"),
            Some(token),
            None,
        )
        .await
    }

    /// Calls `PATCH /api/v1/devices/{endpoint_id}` to sync the device name or favorite state.
    pub async fn patch_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
        req: &PatchDeviceRequest,
    ) -> Result<ServerDeviceView, String> {
        let base = Self::normalize_base_url(server_url)?;
        self.send_json(
            Method::PATCH,
            &format!("{base}/api/v1/devices/{endpoint_id}"),
            Some(token),
            Some(req),
        )
        .await
    }

    /// Calls `DELETE /api/v1/devices/{endpoint_id}` to unbind and delete the given device from the
    /// current account.
    pub async fn delete_device(
        &self,
        server_url: &str,
        token: &str,
        endpoint_id: &str,
    ) -> Result<(), String> {
        let base = Self::normalize_base_url(server_url)?;
        let _: serde_json::Value = self
            .send_json::<(), _>(
                Method::DELETE,
                &format!("{base}/api/v1/devices/{endpoint_id}"),
                Some(token),
                None,
            )
            .await?;
        Ok(())
    }

    /// Sends JSON requests uniformly, flattening detailed errors into the readable strings existing
    /// interfaces use.
    async fn send_json<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, String>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        self.send_json_detailed(method, url, bearer_token, body)
            .await
            .map_err(|err| err.message)
    }

    /// Sends a JSON request keeping the structured error classification; only the registration
    /// interface needs this detailed version.
    async fn send_json_detailed<B, R>(
        &self,
        method: Method,
        url: &str,
        bearer_token: Option<&str>,
        body: Option<&B>,
    ) -> Result<R, ServerRequestError>
    where
        B: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        let mut req = self.http.request(method, url);
        if let Some(token) = bearer_token {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(payload) = body {
            let encoded = serde_json::to_vec(payload).map_err(|err| {
                ServerRequestError::local(format!("Failed to serialize the request body: {err}"))
            })?;
            req = req
                .header(CONTENT_TYPE, "application/json; charset=utf-8")
                .body(encoded);
        }

        let response = req.send().await.map_err(|err| {
            ServerRequestError::local(format!("Cannot connect to the self-hosted server: {err}"))
        })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| {
            ServerRequestError::local(format!("Failed to read the server response: {err}"))
        })?;

        if !status.is_success() {
            return Err(parse_server_error(status, &bytes));
        }

        serde_json::from_slice(&bytes).map_err(|err| {
            ServerRequestError::local(format!(
                "Failed to parse the server JSON response (HTTP {}): {err}",
                status.as_u16()
            ))
        })
    }
}

/// Converts the domain `DeviceOs` into the lowercase enum string the `nndesk-server` API expects.
pub const fn device_os_to_api(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "windows",
        DeviceOs::MacOs => "macos",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

/// Parses the `os` string returned by `nndesk-server` into the domain `DeviceOs`.
pub fn api_to_device_os(raw: &str) -> DeviceOs {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => DeviceOs::Windows,
        "macos" | "darwin" => DeviceOs::MacOs,
        "linux" => DeviceOs::Linux,
        _ => DeviceOs::Unknown,
    }
}

/// Returns whether a server device entry belongs to a pure controller (`role == "controller"` or
/// the mobile systems `android` / `ios`),
/// so uncontrollable controller nodes in abnormal or full responses do not get mixed into the
/// desktop controlled host device book.
pub fn is_controller_device_view(view: &ServerDeviceView) -> bool {
    if view
        .role
        .as_deref()
        .is_some_and(|role| role.trim().eq_ignore_ascii_case("controller"))
    {
        return true;
    }
    matches!(
        view.os.trim().to_ascii_lowercase().as_str(),
        "android" | "ios"
    )
}
