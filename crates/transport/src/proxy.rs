//! HTTP/HTTPS proxy auto-detection module for public N0 relays and Pkarr discovery:
//! - the standard environment variables `HTTPS_PROXY` / `https_proxy` / `HTTP_PROXY` / `http_proxy`
//!   are read first;
//! - on Windows with no environment variable, it falls back to the system proxy registry
//!   `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` (`ProxyEnable == 1` and
//!   `ProxyServer`);
//! - only HTTP CONNECT compatible `http://` / `https://` proxies are accepted, skipping `socks*` to
//!   match the `iroh-relay` client's capabilities.
//!
//! @author kongweiguang

use std::{env, str::FromStr};

use iroh::RelayUrl;

/// Resolves a usable HTTP/HTTPS proxy `RelayUrl` (losslessly convertible to `url::Url`) in the
/// order "environment variables first -> Windows system proxy fallback".
///
/// Only called in `RelayPolicy::DefaultN0` mode, so LAN direct connections or domestic self-hosted
/// relays are never misrouted to an overseas system proxy.
pub fn resolve_system_http_proxy() -> Option<RelayUrl> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(raw) = env::var(key)
            && let Some(url) = normalize_http_proxy_url(&raw)
        {
            return Some(url);
        }
    }
    #[cfg(windows)]
    {
        if let Some(raw) = windows_registry::read_system_proxy_server()
            && let Some(url) = parse_windows_proxy_server(&raw)
        {
            return Some(url);
        }
    }
    None
}

/// Normalizes a single proxy string into an `http://` or `https://` proxy URL supported by
/// `iroh-relay`.
///
/// A bare `host:port` gets the `http://` prefix automatically; `socks*`, empty strings or inputs
/// without a host return `None`.
pub fn normalize_http_proxy_url(raw: &str) -> Option<RelayUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        let lower = trimmed.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return None;
        }
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = RelayUrl::from_str(&candidate).ok()?;
    let scheme = parsed.scheme();
    if (scheme == "http" || scheme == "https") && parsed.host_str().is_some() {
        Some(parsed)
    } else {
        None
    }
}

/// Parses the Windows `ProxyServer` registry value: supports both `127.0.0.1:7890` and the
/// per-protocol `http=...;https=...;socks=...` format.
///
/// With a per-protocol mapping, `https=` is preferred (matching N0 relays and Pkarr HTTPS), then
/// `http=`, ignoring `socks=` and `ftp=` automatically.
pub fn parse_windows_proxy_server(raw: &str) -> Option<RelayUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return normalize_http_proxy_url(trimmed);
    }

    let mut https_candidate: Option<&str> = None;
    let mut http_candidate: Option<&str> = None;
    for entry in trimmed.split(';') {
        let piece = entry.trim();
        let Some((scheme, target)) = piece.split_once('=') else {
            continue;
        };
        let scheme = scheme.trim().to_ascii_lowercase();
        let target = target.trim();
        if target.is_empty() {
            continue;
        }
        if scheme == "https" && https_candidate.is_none() {
            https_candidate = Some(target);
        } else if scheme == "http" && http_candidate.is_none() {
            http_candidate = Some(target);
        }
    }

    https_candidate
        .and_then(normalize_http_proxy_url)
        .or_else(|| http_candidate.and_then(normalize_http_proxy_url))
}

#[cfg(windows)]
mod windows_registry {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
    }

    /// RAII registry handle guard, ensuring the handle is released exactly on every exit path.
    struct RegKeyGuard(isize);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned successfully by `RegOpenKeyExW` and is closed only
            // once, here.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    /// Reads the current user's WinINET system proxy config on Windows; returns `ProxyServer` only
    /// when `ProxyEnable == 1`.
    pub(super) fn read_system_proxy_server() -> Option<String> {
        let sub_key = to_wide("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings");
        let mut raw_hkey: isize = 0;
        // SAFETY: `sub_key` is NUL-terminated UTF-16, and `raw_hkey` is managed by `RegKeyGuard`
        // after success.
        let open_rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut raw_hkey,
            )
        };
        if open_rc != ERROR_SUCCESS {
            return None;
        }
        let hkey = RegKeyGuard(raw_hkey);

        if read_dword(hkey.0, "ProxyEnable").unwrap_or(0) == 0 {
            return None;
        }
        read_string(hkey.0, "ProxyServer")
    }

    /// Reads a 32-bit `REG_DWORD` value under the given registry key.
    fn read_dword(hkey: isize, name: &str) -> Option<u32> {
        let wide_name = to_wide(name);
        let mut value_type: u32 = 0;
        let mut data: u32 = 0;
        let mut byte_len: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: the `data` buffer size strictly matches `byte_len` of 4 bytes, and the pointer is
        // valid and aligned.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                (&mut data as *mut u32).cast::<u8>(),
                &mut byte_len,
            )
        };
        if rc == ERROR_SUCCESS && value_type == REG_DWORD && byte_len == 4 {
            Some(data)
        } else {
            None
        }
    }

    /// Reads a UTF-16 `REG_SZ` / `REG_EXPAND_SZ` string value under the given registry key.
    fn read_string(hkey: isize, name: &str) -> Option<String> {
        let wide_name = to_wide(name);
        let mut value_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: the first call passes a null pointer to query the required byte length; read-only
        // with no out-of-bounds writes.
        let probe_rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                std::ptr::null_mut(),
                &mut byte_len,
            )
        };
        if probe_rc != ERROR_SUCCESS
            || (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
            || byte_len == 0
            || byte_len > 8192
        {
            return None;
        }

        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_bytes = (buf.len() * 2) as u32;
        // SAFETY: the `buf` byte capacity exactly matches `actual_bytes`, and `wide_name` is
        // NUL-terminated.
        let read_rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        if read_rc != ERROR_SUCCESS {
            return None;
        }
        let valid_u16s = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..valid_u16s];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]).trim().to_owned();
        if text.is_empty() { None } else { Some(text) }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}
