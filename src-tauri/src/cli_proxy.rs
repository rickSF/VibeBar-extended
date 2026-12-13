//! Fast local proxy resolution for spawned official CLI subprocesses.
//!
//! Zero OAuth / zero HTTP to provider APIs: performs only a bounded local TCP port
//! liveness check for loopback proxy URLs and reads the OS system proxy when needed.
//!
//! Fixes two desktop failure modes:
//! 1. GUI launches (macOS Finder/LaunchAgent, Windows Explorer) have no proxy env vars,
//!    causing spawned CLIs to miss the OS system proxy in non-TUN environments.
//! 2. Terminal/IDE launches can leave behind ephemeral loopback proxy env vars (e.g.
//!    `http://127.0.0.1:59718`) whose port dies once the parent session closes, causing
//!    spawned CLIs to inherit the dead proxy and hang until quota timeout expires.

use crate::updater::{detect_os_system_no_proxy, detect_os_system_proxy, normalize_proxy_url};
use portable_pty::CommandBuilder;
use std::cell::RefCell;
use std::collections::HashSet;
use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;
use url::{Host, Url};

const PROXY_ENV_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

// Set lowercase first and uppercase last so case-insensitive environments (Windows)
// retain canonical uppercase key names while Unix receives both cases.
const PROXY_ENV_KEYS_INJECT_ORDER: [&str; 6] = [
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

const NO_PROXY_ENV_KEYS: [&str; 2] = ["NO_PROXY", "no_proxy"];
const NO_PROXY_ENV_KEYS_INJECT_ORDER: [&str; 2] = ["no_proxy", "NO_PROXY"];
const DEFAULT_NO_PROXY: &str = "localhost,127.0.0.1,::1";
const LOOPBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliProxyAction {
    /// Leave inherited process proxy environment variables untouched.
    KeepInherited,
    /// Remove specific dead loopback proxy environment variables while preserving
    /// remaining live or non-loopback proxy environment variables, and optionally
    /// backfill HTTPS proxy variables so HTTPS requests do not bypass a live proxy.
    SanitizeProxyEnv {
        remove_keys: Vec<String>,
        set_entries: Vec<(&'static str, String)>,
    },
    /// Remove all dead inherited proxy environment variables (fall back to direct connection).
    ClearProxyEnv,
    /// Inject a verified HTTP/HTTPS OS system proxy URL across standard proxy env vars.
    InjectProxy {
        proxy_url: String,
        no_proxy: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliProxyPlan {
    pub action: CliProxyAction,
}

thread_local! {
    static PROXY_PLAN_OVERRIDE: RefCell<Option<CliProxyPlan>> = const { RefCell::new(None) };
}

struct ProxyPlanOverrideGuard {
    prev: Option<CliProxyPlan>,
}

impl Drop for ProxyPlanOverrideGuard {
    fn drop(&mut self) {
        PROXY_PLAN_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = self.prev.take();
        });
    }
}

/// Temporarily override `resolve_cli_proxy_plan()` on the current thread (e.g. for fallback retries).
/// Restores any previous override automatically on normal return or unwind.
pub fn with_proxy_plan_override<T>(plan: CliProxyPlan, f: impl FnOnce() -> T) -> T {
    let prev = PROXY_PLAN_OVERRIDE.with(|cell| cell.borrow_mut().replace(plan));
    let _guard = ProxyPlanOverrideGuard { prev };
    f()
}

fn is_http_proxy_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn is_http_proxy_url_str(raw: &str) -> bool {
    Url::parse(raw)
        .map(|u| is_http_proxy_scheme(&u))
        .unwrap_or(false)
}

const HTTP_ONLY_PROXY_ENV_KEYS: [&str; 4] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
];

const ALL_PROXY_ENV_KEYS_INJECT_ORDER: [&str; 2] = ["all_proxy", "ALL_PROXY"];

impl CliProxyPlan {
    pub fn apply_to_pty_command(&self, cmd: &mut CommandBuilder) {
        #[cfg(target_os = "linux")]
        crate::linux_env::prepare_pty(cmd);

        match &self.action {
            CliProxyAction::KeepInherited => {}
            CliProxyAction::SanitizeProxyEnv {
                remove_keys,
                set_entries,
            } => {
                for key in remove_keys {
                    cmd.env_remove(key);
                }
                for (key, value) in set_entries {
                    cmd.env(*key, value);
                }
            }
            CliProxyAction::ClearProxyEnv => {
                for key in PROXY_ENV_KEYS {
                    cmd.env_remove(key);
                }
            }
            CliProxyAction::InjectProxy {
                proxy_url,
                no_proxy,
            } => {
                if is_http_proxy_url_str(proxy_url) {
                    for key in PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, proxy_url);
                    }
                } else {
                    // Defense in depth: never place non-HTTP(S) schemes (e.g. socks5h://)
                    // into HTTP_PROXY/HTTPS_PROXY where Node undici / Python httpx fail.
                    for key in HTTP_ONLY_PROXY_ENV_KEYS {
                        cmd.env_remove(key);
                    }
                    for key in ALL_PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, proxy_url);
                    }
                }
                if let Some(no_proxy_val) = no_proxy {
                    for key in NO_PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, no_proxy_val);
                    }
                }
            }
        }
    }

    pub fn apply_to_std_command(&self, cmd: &mut Command) {
        #[cfg(target_os = "linux")]
        crate::linux_env::prepare_command(cmd);

        match &self.action {
            CliProxyAction::KeepInherited => {}
            CliProxyAction::SanitizeProxyEnv {
                remove_keys,
                set_entries,
            } => {
                for key in remove_keys {
                    cmd.env_remove(key);
                }
                for (key, value) in set_entries {
                    cmd.env(*key, value);
                }
            }
            CliProxyAction::ClearProxyEnv => {
                for key in PROXY_ENV_KEYS {
                    cmd.env_remove(key);
                }
            }
            CliProxyAction::InjectProxy {
                proxy_url,
                no_proxy,
            } => {
                if is_http_proxy_url_str(proxy_url) {
                    for key in PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, proxy_url);
                    }
                } else {
                    for key in HTTP_ONLY_PROXY_ENV_KEYS {
                        cmd.env_remove(key);
                    }
                    for key in ALL_PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, proxy_url);
                    }
                }
                if let Some(no_proxy_val) = no_proxy {
                    for key in NO_PROXY_ENV_KEYS_INJECT_ORDER {
                        cmd.env(key, no_proxy_val);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LoopbackTarget {
    Ip(IpAddr),
    Localhost,
}

fn classify_local_ip(ip: IpAddr) -> Option<LoopbackTarget> {
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            Some(LoopbackTarget::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)))
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            Some(LoopbackTarget::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST)))
        }
        ip if ip.is_loopback() => Some(LoopbackTarget::Ip(ip)),
        _ => None,
    }
}

fn classify_loopback_host(url: &Url) -> Option<LoopbackTarget> {
    match url.host()? {
        Host::Ipv4(ip) => classify_local_ip(IpAddr::V4(ip)),
        Host::Ipv6(ip) => classify_local_ip(IpAddr::V6(ip)),
        Host::Domain(host) => {
            if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.") {
                return Some(LoopbackTarget::Localhost);
            }
            // Non-special URL schemes (such as `socks5://` and `socks5h://`) parse IP literals
            // into `Host::Domain(...)` per WHATWG URL rules.
            let stripped = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            if let Ok(ip) = stripped.parse::<IpAddr>() {
                return classify_local_ip(ip);
            }
            None
        }
    }
}

pub(crate) fn is_loopback_proxy(url: &Url) -> bool {
    classify_loopback_host(url).is_some()
}

fn proxy_port(url: &Url) -> Option<u16> {
    url.port_or_known_default().or_else(|| match url.scheme() {
        "socks5" | "socks5h" => Some(1080),
        _ => None,
    })
}

fn loopback_probe_addrs(url: &Url) -> Vec<SocketAddr> {
    let Some(port) = proxy_port(url).filter(|&p| p != 0) else {
        return Vec::new();
    };
    match classify_loopback_host(url) {
        Some(LoopbackTarget::Ip(ip)) => vec![SocketAddr::new(ip, port)],
        Some(LoopbackTarget::Localhost) => vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ],
        None => Vec::new(),
    }
}

fn loopback_cache_key(url: &Url) -> Option<(LoopbackTarget, u16)> {
    let target = classify_loopback_host(url)?;
    let port = proxy_port(url)?;
    Some((target, port))
}

fn format_env_proxy_url(url: &Url) -> String {
    if url.path() == "/" && url.query().is_none() && url.fragment().is_none() {
        url.as_str().trim_end_matches('/').to_string()
    } else {
        url.as_str().to_string()
    }
}

pub(crate) fn is_proxy_url_reachable(url: &Url) -> bool {
    if !is_loopback_proxy(url) {
        return true;
    }
    let addrs = loopback_probe_addrs(url);
    if addrs.is_empty() {
        return false;
    }
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, LOOPBACK_PROBE_TIMEOUT).is_ok())
}

fn has_wildcard_no_proxy_value(raw: &str) -> bool {
    raw.split([',', ';'])
        .map(str::trim)
        .any(|entry| entry == "*")
}

fn has_usable_inherited_no_proxy(no_proxy_entries: &[(&str, String)]) -> bool {
    let mut found_non_empty = false;
    for (_, val) in no_proxy_entries {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Wildcard `NO_PROXY=*` disables proxying for every host; overwrite it when injecting.
        if has_wildcard_no_proxy_value(trimmed) {
            return false;
        }
        if trimmed.split([',', ';']).any(|part| !part.trim().is_empty()) {
            found_non_empty = true;
        }
    }
    found_non_empty
}

fn merge_no_proxy_with_defaults(os_no_proxy: Option<&str>) -> String {
    let mut result: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_unique = |entry: &str| {
        let trimmed = entry.trim();
        if trimmed.is_empty()
            || trimmed == "*"
            || trimmed.eq_ignore_ascii_case("<local>")
        {
            return;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            result.push(trimmed.to_string());
        }
    };

    for default_entry in DEFAULT_NO_PROXY.split(',') {
        push_unique(default_entry);
    }
    if let Some(extra) = os_no_proxy {
        for entry in extra.split([',', ';']) {
            push_unique(entry);
        }
    }

    result.join(",")
}

/// Heuristic classifier for transient network / proxy / sleep-wake errors that warrant
/// proxy fallback retry or fast wake recovery instead of immediate long backoff.
pub fn looks_like_transient_network_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if [
        "not signed in",
        "not logged in",
        "not found",
        "run `",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return false;
    }

    [
        "error sending request",
        "timed out",
        "timeout",
        "connection refused",
        "connection reset",
        "broken pipe",
        "network",
        "proxy",
        "dns",
        "could not resolve",
        "eof",
        "transport_",
        "tls",
        "ssl",
        "502",
        "503",
        "504",
        "fetch failed",
        "econnrefused",
        "econnreset",
        "etimedout",
        "enotfound",
        "eai_again",
        "enetunreach",
        "ehostunreach",
        "socket hang up",
        "failed to fetch usage",
        "network or rate-limit api error",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(crate) fn resolve_cli_proxy_plan_with<FDetect, FNoProxy, FProbe>(
    env_entries: &[(&str, String)],
    no_proxy_entries: &[(&str, String)],
    detect_os_proxy: FDetect,
    detect_os_no_proxy: FNoProxy,
    mut probe_reachable: FProbe,
) -> CliProxyPlan
where
    FDetect: FnOnce() -> Option<String>,
    FNoProxy: FnOnce() -> Option<String>,
    FProbe: FnMut(&Url) -> bool,
{
    let configured: Vec<(&str, &str)> = env_entries
        .iter()
        .map(|(k, v)| (*k, v.trim()))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    let has_usable_no_proxy = has_usable_inherited_no_proxy(no_proxy_entries);

    let mut live_loopback_targets: HashSet<(LoopbackTarget, u16)> = HashSet::new();
    let mut dead_loopback_targets: HashSet<(LoopbackTarget, u16)> = HashSet::new();

    if configured.is_empty() {
        // Case 3: No proxy env vars configured in this process -> try OS system proxy.
        // Only auto-inject HTTP/HTTPS proxies: SOCKS URLs (e.g. socks5h://) crash
        // Node undici CLIs (mmx) and Python httpx CLIs (kimi).
        if let Some(raw_os_proxy) = detect_os_proxy() {
            if let Ok(url) = normalize_proxy_url(&raw_os_proxy) {
                if is_http_proxy_scheme(&url) {
                    let reachable = !is_loopback_proxy(&url) || probe_reachable(&url);
                    if reachable {
                        let no_proxy = if has_usable_no_proxy {
                            None
                        } else {
                            Some(merge_no_proxy_with_defaults(
                                detect_os_no_proxy().as_deref(),
                            ))
                        };
                        return CliProxyPlan {
                            action: CliProxyAction::InjectProxy {
                                proxy_url: format_env_proxy_url(&url),
                                no_proxy,
                            },
                        };
                    }
                }
            }
        }
        return CliProxyPlan {
            action: CliProxyAction::KeepInherited,
        };
    }

    // Env proxy vars are configured: classify EVERY configured variable so a live or
    // non-loopback key never masks a dead loopback sibling (e.g. dead HTTPS_PROXY alongside
    // live ALL_PROXY, or dead lowercase https_proxy alongside live uppercase HTTPS_PROXY).
    let mut dead_keys: Vec<String> = Vec::new();
    let mut has_live_or_unknown = false;
    let mut removed_https_proxy = false;
    let mut has_live_https_proxy = false;
    let mut live_http_fallback: Option<String> = None;

    for (key, raw) in configured {
        let Ok(url) = normalize_proxy_url(raw) else {
            // Unrecognized non-empty value: cannot prove it is a dead loopback port.
            has_live_or_unknown = true;
            if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                has_live_https_proxy = true;
            }
            continue;
        };

        if !is_loopback_proxy(&url) {
            // Non-loopback env proxy -> keep intact.
            has_live_or_unknown = true;
            if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                has_live_https_proxy = true;
            } else if is_http_proxy_scheme(&url) && live_http_fallback.is_none() {
                live_http_fallback = Some(format_env_proxy_url(&url));
            }
            continue;
        }

        let cache_key = loopback_cache_key(&url);
        if let Some(ref ck) = cache_key {
            if live_loopback_targets.contains(ck) {
                has_live_or_unknown = true;
                if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                    has_live_https_proxy = true;
                } else if is_http_proxy_scheme(&url) && live_http_fallback.is_none() {
                    live_http_fallback = Some(format_env_proxy_url(&url));
                }
                continue;
            }
            if dead_loopback_targets.contains(ck) {
                if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                    removed_https_proxy = true;
                }
                dead_keys.push(key.to_string());
                continue;
            }
        }

        if probe_reachable(&url) {
            if let Some(ck) = cache_key {
                live_loopback_targets.insert(ck);
            }
            has_live_or_unknown = true;
            if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                has_live_https_proxy = true;
            } else if is_http_proxy_scheme(&url) && live_http_fallback.is_none() {
                live_http_fallback = Some(format_env_proxy_url(&url));
            }
        } else {
            if let Some(ck) = cache_key {
                dead_loopback_targets.insert(ck);
            }
            if key.eq_ignore_ascii_case("HTTPS_PROXY") {
                removed_https_proxy = true;
            }
            dead_keys.push(key.to_string());
        }
    }

    if dead_keys.is_empty() {
        // Case 1: All configured env proxy vars are live or non-loopback.
        return CliProxyPlan {
            action: CliProxyAction::KeepInherited,
        };
    }

    if has_live_or_unknown {
        // Case 1c (mixed): Remove dead loopback env vars while preserving remaining live/non-loopback
        // proxy settings. If HTTPS_PROXY/https_proxy was dead and no live HTTPS proxy remains,
        // backfill from a live HTTP/HTTPS sibling or reachable OS system proxy so HTTPS requests
        // do not silently bypass the proxy.
        let mut set_entries: Vec<(&'static str, String)> = Vec::new();
        if removed_https_proxy && !has_live_https_proxy {
            let backfill = if let Some(url) = live_http_fallback {
                Some(url)
            } else if let Some(raw_os_proxy) = detect_os_proxy() {
                normalize_proxy_url(&raw_os_proxy)
                    .ok()
                    .filter(|url| {
                        is_http_proxy_scheme(url)
                            && if !is_loopback_proxy(url) {
                                true
                            } else if loopback_cache_key(url)
                                .as_ref()
                                .is_some_and(|key| dead_loopback_targets.contains(key))
                            {
                                false
                            } else {
                                probe_reachable(url)
                            }
                    })
                    .map(|url| format_env_proxy_url(&url))
            } else {
                None
            };
            if let Some(url) = backfill {
                // Lowercase first, uppercase last so case-insensitive environments retain HTTPS_PROXY.
                set_entries.push(("https_proxy", url.clone()));
                set_entries.push(("HTTPS_PROXY", url));
            }
        }
        return CliProxyPlan {
            action: CliProxyAction::SanitizeProxyEnv {
                remove_keys: dead_keys,
                set_entries,
            },
        };
    }

    // Case 2: All configured env proxy URLs point to dead loopback ports.
    // Check OS system proxy (strictly HTTP/HTTPS & excluding env fallback) and inject if reachable.
    if let Some(raw_os_proxy) = detect_os_proxy() {
        if let Ok(url) = normalize_proxy_url(&raw_os_proxy) {
            if is_http_proxy_scheme(&url) {
                let reachable = if !is_loopback_proxy(&url) {
                    true
                } else if loopback_cache_key(&url)
                    .as_ref()
                    .is_some_and(|key| dead_loopback_targets.contains(key))
                {
                    false
                } else {
                    probe_reachable(&url)
                };

                if reachable {
                    let no_proxy = if has_usable_no_proxy {
                        None
                    } else {
                        Some(merge_no_proxy_with_defaults(
                            detect_os_no_proxy().as_deref(),
                        ))
                    };
                    return CliProxyPlan {
                        action: CliProxyAction::InjectProxy {
                            proxy_url: format_env_proxy_url(&url),
                            no_proxy,
                        },
                    };
                }
            }
        }
    }

    // No usable HTTP/HTTPS OS proxy -> clear dead proxy env vars so child connects directly.
    CliProxyPlan {
        action: CliProxyAction::ClearProxyEnv,
    }
}

fn fallback_proxy_plan_after_error_with<FDetect, FNoProxy, FProbe>(
    used: &CliProxyPlan,
    env_entries: &[(&str, String)],
    no_proxy_entries: &[(&str, String)],
    detect_os_proxy: FDetect,
    detect_os_no_proxy: FNoProxy,
    mut probe_reachable: FProbe,
) -> Option<CliProxyPlan>
where
    FDetect: FnOnce() -> Option<String>,
    FNoProxy: FnOnce() -> Option<String>,
    FProbe: FnMut(&Url) -> bool,
{
    let mut active_entries: Vec<(&str, String)> = Vec::new();
    match &used.action {
        CliProxyAction::KeepInherited => {
            for (k, v) in env_entries {
                if !v.trim().is_empty() {
                    active_entries.push((*k, v.trim().to_string()));
                }
            }
        }
        CliProxyAction::SanitizeProxyEnv {
            remove_keys,
            set_entries,
        } => {
            for (k, v) in env_entries {
                if v.trim().is_empty() {
                    continue;
                }
                let removed = remove_keys.iter().any(|rk| {
                    #[cfg(windows)]
                    {
                        rk.eq_ignore_ascii_case(*k)
                    }
                    #[cfg(not(windows))]
                    {
                        rk.as_str() == *k
                    }
                });
                if !removed {
                    active_entries.push((*k, v.trim().to_string()));
                }
            }
            for (k, v) in set_entries {
                if v.trim().is_empty() {
                    continue;
                }
                active_entries.retain(|(ek, _)| {
                    #[cfg(windows)]
                    {
                        !ek.eq_ignore_ascii_case(*k)
                    }
                    #[cfg(not(windows))]
                    {
                        *ek != *k
                    }
                });
                active_entries.push((*k, v.trim().to_string()));
            }
        }
        CliProxyAction::InjectProxy { .. } => {
            return Some(CliProxyPlan {
                action: CliProxyAction::ClearProxyEnv,
            });
        }
        CliProxyAction::ClearProxyEnv => {
            return None;
        }
    }

    let has_wildcard_no_proxy = no_proxy_entries
        .iter()
        .any(|(_, v)| has_wildcard_no_proxy_value(v.trim()));
    let has_usable_no_proxy = has_usable_inherited_no_proxy(no_proxy_entries);

    if let Some(raw_os_proxy) = detect_os_proxy() {
        if let Ok(os_url) = normalize_proxy_url(&raw_os_proxy) {
            if is_http_proxy_scheme(&os_url)
                && (!is_loopback_proxy(&os_url) || probe_reachable(&os_url))
            {
                let os_formatted = format_env_proxy_url(&os_url);
                let has_active_https = active_entries
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("HTTPS_PROXY"));
                let all_active_match_os = !active_entries.is_empty()
                    && has_active_https
                    && active_entries.iter().all(|(_, v)| {
                        normalize_proxy_url(v)
                            .ok()
                            .map(|u| format_env_proxy_url(&u).eq_ignore_ascii_case(&os_formatted))
                            .unwrap_or(false)
                    });

                if !all_active_match_os || has_wildcard_no_proxy {
                    let no_proxy = if has_usable_no_proxy {
                        None
                    } else {
                        Some(merge_no_proxy_with_defaults(
                            detect_os_no_proxy().as_deref(),
                        ))
                    };
                    return Some(CliProxyPlan {
                        action: CliProxyAction::InjectProxy {
                            proxy_url: os_formatted,
                            no_proxy,
                        },
                    });
                }
            }
        }
    }

    if !active_entries.is_empty() {
        return Some(CliProxyPlan {
            action: CliProxyAction::ClearProxyEnv,
        });
    }

    None
}

/// Compute an alternative proxy plan to retry after a transient network failure under `used`.
pub fn fallback_proxy_plan_after_error(used: &CliProxyPlan) -> Option<CliProxyPlan> {
    let env_entries: Vec<(&'static str, String)> = PROXY_ENV_KEYS
        .iter()
        .filter_map(|&key| env::var(key).ok().map(|v| (key, v)))
        .collect();
    let no_proxy_entries: Vec<(&'static str, String)> = NO_PROXY_ENV_KEYS
        .iter()
        .filter_map(|&key| env::var(key).ok().map(|v| (key, v)))
        .collect();

    fallback_proxy_plan_after_error_with(
        used,
        &env_entries,
        &no_proxy_entries,
        detect_os_system_proxy,
        detect_os_system_no_proxy,
        is_proxy_url_reachable,
    )
}

/// Resolve how proxy environment variables should be configured for a spawned official CLI.
pub fn resolve_cli_proxy_plan() -> CliProxyPlan {
    if let Some(overridden) = PROXY_PLAN_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return overridden;
    }

    let env_entries: Vec<(&'static str, String)> = PROXY_ENV_KEYS
        .iter()
        .filter_map(|&key| env::var(key).ok().map(|v| (key, v)))
        .collect();
    let no_proxy_entries: Vec<(&'static str, String)> = NO_PROXY_ENV_KEYS
        .iter()
        .filter_map(|&key| env::var(key).ok().map(|v| (key, v)))
        .collect();

    resolve_cli_proxy_plan_with(
        &env_entries,
        &no_proxy_entries,
        detect_os_system_proxy,
        detect_os_system_no_proxy,
        is_proxy_url_reachable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn bind_live_ipv4_port() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback listener");
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn allocate_dead_ipv4_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    #[test]
    fn detects_loopback_and_non_loopback_proxy_hosts() {
        for raw in [
            "http://127.0.0.1:7897",
            "http://127.0.1.1:8080",
            "http://0.0.0.0:7897",
            "http://localhost:7897",
            "http://LOCALHOST:7897",
            "http://[::1]:7897",
            "http://[::]:7897",
            "socks5://127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
            "socks5h://0.0.0.0:1080",
            "socks5h://[::1]:1080",
            "socks5h://[::]:1080",
            "socks5h://localhost:1080",
            "[::1]:7897",
            "0.0.0.0:7897",
        ] {
            let url = normalize_proxy_url(raw).expect("valid proxy URL");
            assert!(is_loopback_proxy(&url), "expected loopback for {raw}");
        }

        // Unspecified bind addresses must probe concrete loopback addresses (Windows rejects 0.0.0.0).
        let unspec_v4 = normalize_proxy_url("http://0.0.0.0:7897").unwrap();
        assert_eq!(
            loopback_probe_addrs(&unspec_v4),
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7897)]
        );
        let unspec_v6 = normalize_proxy_url("http://[::]:7897").unwrap();
        assert_eq!(
            loopback_probe_addrs(&unspec_v6),
            vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 7897)]
        );

        for raw in [
            "http://192.168.1.10:7897",
            "http://10.0.0.2:3128",
            "http://proxy.example.com:8080",
            "socks5h://192.168.1.10:1080",
            "socks5h://proxy.internal:1080",
        ] {
            let url = normalize_proxy_url(raw).expect("valid proxy URL");
            assert!(!is_loopback_proxy(&url), "expected non-loopback for {raw}");
        }
    }

    #[test]
    fn dead_socks5_loopback_env_proxy_falls_back_to_live_os_proxy() {
        let dead_port = allocate_dead_ipv4_port();
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let env_entries = vec![
            ("ALL_PROXY", format!("socks5://127.0.0.1:{dead_port}")),
            ("all_proxy", format!("socks5h://127.0.0.1:{dead_port}")),
        ];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            }
        );
    }

    #[test]
    fn live_loopback_env_proxy_keeps_inherited_without_querying_os_proxy() {
        let (_listener, live_port) = bind_live_ipv4_port();
        let env_entries = vec![
            ("HTTPS_PROXY", format!("http://127.0.0.1:{live_port}")),
            ("HTTP_PROXY", format!("http://127.0.0.1:{live_port}")),
        ];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || panic!("OS proxy detector should not be called when env proxy is live"),
            || panic!("OS no_proxy detector should not be called when env proxy is live"),
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::KeepInherited);
    }

    #[test]
    fn live_localhost_env_proxy_keeps_inherited() {
        let (_listener, live_port) = bind_live_ipv4_port();
        let env_entries = vec![("HTTPS_PROXY", format!("http://localhost:{live_port}"))];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || panic!("OS proxy detector should not be called when localhost env proxy is live"),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::KeepInherited);
    }

    #[test]
    fn live_ipv6_loopback_env_proxy_keeps_inherited() {
        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            // Skip cleanly on environments without IPv6 loopback enabled.
            return;
        };
        let live_port = listener.local_addr().unwrap().port();
        let env_entries = vec![("HTTPS_PROXY", format!("http://[::1]:{live_port}"))];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || panic!("OS proxy detector should not be called when [::1] env proxy is live"),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::KeepInherited);
        drop(listener);
    }

    #[test]
    fn non_loopback_env_proxy_keeps_inherited_without_probing() {
        let env_entries = vec![("HTTPS_PROXY", "http://proxy.corp.internal:8080".to_string())];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || panic!("OS proxy detector should not be called for non-loopback env proxy"),
            || None,
            |_| panic!("TCP probe should not run for non-loopback env proxy"),
        );

        assert_eq!(plan.action, CliProxyAction::KeepInherited);
    }

    #[test]
    fn dead_loopback_env_proxy_falls_back_to_live_os_proxy() {
        let dead_port = allocate_dead_ipv4_port();
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let env_entries = vec![
            ("HTTP_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("ALL_PROXY", format!("http://127.0.0.1:{dead_port}")),
        ];

        let probe_calls = AtomicUsize::new(0);
        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || Some("192.168.0.0/16,*.local,localhost".to_string()),
            |url| {
                probe_calls.fetch_add(1, Ordering::Relaxed);
                is_proxy_url_reachable(url)
            },
        );

        // Duplicate dead env proxy target is probed once, then OS proxy is probed once.
        assert_eq!(probe_calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: Some("localhost,127.0.0.1,::1,192.168.0.0/16,*.local".to_string()),
            }
        );
    }

    #[test]
    fn dead_loopback_env_proxy_with_live_os_proxy_preserves_existing_no_proxy() {
        let dead_port = allocate_dead_ipv4_port();
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let env_entries = vec![("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}"))];
        let no_proxy_entries = vec![("NO_PROXY", "corp.internal".to_string())];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &no_proxy_entries,
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || panic!("OS no_proxy should not be queried when valid NO_PROXY already exists"),
            is_proxy_url_reachable,
        );

        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: None,
            }
        );
    }

    #[test]
    fn wildcard_no_proxy_is_overwritten_when_injecting_os_proxy() {
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let no_proxy_entries = vec![("NO_PROXY", "*".to_string())];

        let plan = resolve_cli_proxy_plan_with(
            &[],
            &no_proxy_entries,
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || Some("*.local,<local>,10.0.0.0/8".to_string()),
            is_proxy_url_reachable,
        );

        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: Some("localhost,127.0.0.1,::1,*.local,10.0.0.0/8".to_string()),
            }
        );

        // Comma-delimited wildcard alongside another host is also rejected.
        let mixed_wildcard = vec![("no_proxy", "localhost, * ".to_string())];
        let plan2 = resolve_cli_proxy_plan_with(
            &[],
            &mixed_wildcard,
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan2.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            }
        );
    }

    #[test]
    fn dead_loopback_env_proxy_without_os_proxy_clears_proxy_env() {
        let dead_port = allocate_dead_ipv4_port();
        let env_entries = vec![
            ("HTTP_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}")),
        ];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || None,
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::ClearProxyEnv);
    }

    #[test]
    fn dead_loopback_env_proxy_with_same_dead_os_proxy_clears_without_reprobing() {
        let dead_port = allocate_dead_ipv4_port();
        let env_entries = vec![("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}"))];

        let probe_calls = AtomicUsize::new(0);
        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("http://127.0.0.1:{dead_port}/")),
            || None,
            |url| {
                probe_calls.fetch_add(1, Ordering::Relaxed);
                is_proxy_url_reachable(url)
            },
        );

        assert_eq!(probe_calls.load(Ordering::Relaxed), 1);
        assert_eq!(plan.action, CliProxyAction::ClearProxyEnv);
    }

    #[test]
    fn dead_loopback_env_proxy_with_different_dead_os_proxy_clears_proxy_env() {
        let dead_env_port = allocate_dead_ipv4_port();
        let dead_os_port = allocate_dead_ipv4_port();
        let env_entries = vec![("HTTP_PROXY", format!("http://127.0.0.1:{dead_env_port}"))];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("http://127.0.0.1:{dead_os_port}/")),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::ClearProxyEnv);
    }

    #[test]
    fn no_env_proxy_injects_live_os_system_proxy() {
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let env_entries: Vec<(&str, String)> = vec![("HTTP_PROXY", "   ".to_string())];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("http://127.0.0.1:{os_port}/")),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: format!("http://127.0.0.1:{os_port}"),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            }
        );
    }

    #[test]
    fn no_env_proxy_ignores_dead_os_system_proxy() {
        let dead_os_port = allocate_dead_ipv4_port();
        let plan = resolve_cli_proxy_plan_with(
            &[],
            &[],
            || Some(format!("http://127.0.0.1:{dead_os_port}/")),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::KeepInherited);
    }

    #[test]
    fn no_env_proxy_injects_non_loopback_os_proxy_without_probing() {
        let plan = resolve_cli_proxy_plan_with(
            &[],
            &[],
            || Some("http://proxy.corp.local:3128/".to_string()),
            || None,
            |_| panic!("TCP probe should not run for non-loopback OS proxy"),
        );

        assert_eq!(
            plan.action,
            CliProxyAction::InjectProxy {
                proxy_url: "http://proxy.corp.local:3128".to_string(),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            }
        );
    }

    #[test]
    fn no_env_proxy_does_not_inject_socks_os_system_proxy() {
        let (_os_listener, os_port) = bind_live_ipv4_port();
        for socks_url in [
            format!("socks5h://127.0.0.1:{os_port}"),
            format!("socks5://127.0.0.1:{os_port}"),
        ] {
            let plan = resolve_cli_proxy_plan_with(
                &[],
                &[],
                || Some(socks_url.clone()),
                || None,
                |_| panic!("SOCKS OS proxy should be skipped before probing"),
            );
            assert_eq!(plan.action, CliProxyAction::KeepInherited);
        }
    }

    #[test]
    fn dead_env_proxy_with_socks_only_os_proxy_clears_instead_of_injecting_socks() {
        let dead_port = allocate_dead_ipv4_port();
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let env_entries = vec![("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}"))];

        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || Some(format!("socks5h://127.0.0.1:{os_port}")),
            || None,
            is_proxy_url_reachable,
        );

        assert_eq!(plan.action, CliProxyAction::ClearProxyEnv);
    }

    #[test]
    fn mixed_env_proxies_sanitizes_dead_keys_and_backfills_https_proxy() {
        let dead_port = allocate_dead_ipv4_port();
        let (_live_listener, live_port) = bind_live_ipv4_port();
        let (_os_listener, os_port) = bind_live_ipv4_port();

        // Dead HTTP_PROXY alongside live HTTPS_PROXY -> no backfill needed.
        let env_entries = vec![
            ("HTTP_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("HTTPS_PROXY", format!("http://127.0.0.1:{live_port}")),
        ];
        let plan = resolve_cli_proxy_plan_with(
            &env_entries,
            &[],
            || panic!("OS proxy detector should not be called when a live env proxy exists"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan.action,
            CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTP_PROXY".to_string()],
                set_entries: vec![],
            }
        );

        // Live uppercase HTTPS_PROXY alongside dead lowercase https_proxy -> no backfill needed.
        let env_case_mixed = vec![
            ("HTTPS_PROXY", format!("http://127.0.0.1:{live_port}")),
            ("https_proxy", format!("http://127.0.0.1:{dead_port}")),
        ];
        let plan_case = resolve_cli_proxy_plan_with(
            &env_case_mixed,
            &[],
            || panic!("OS proxy detector should not be called"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan_case.action,
            CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["https_proxy".to_string()],
                set_entries: vec![],
            }
        );

        // Dead HTTPS_PROXY alongside live HTTP_PROXY -> backfills https_proxy & HTTPS_PROXY.
        let live_http_url = format!("http://127.0.0.1:{live_port}");
        let env_dead_https_live_http = vec![
            ("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("HTTP_PROXY", live_http_url.clone()),
        ];
        let plan_backfill_http = resolve_cli_proxy_plan_with(
            &env_dead_https_live_http,
            &[],
            || panic!("OS proxy detector should not be called when live HTTP_PROXY exists"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan_backfill_http.action,
            CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTPS_PROXY".to_string()],
                set_entries: vec![
                    ("https_proxy", live_http_url.clone()),
                    ("HTTPS_PROXY", live_http_url),
                ],
            }
        );

        // Dead HTTPS_PROXY alongside non-loopback HTTP ALL_PROXY -> backfills HTTPS_PROXY.
        let env_non_loopback = vec![
            ("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("ALL_PROXY", "http://proxy.corp.internal:8080".to_string()),
        ];
        let plan_corp = resolve_cli_proxy_plan_with(
            &env_non_loopback,
            &[],
            || panic!("OS proxy detector should not be called"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan_corp.action,
            CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTPS_PROXY".to_string()],
                set_entries: vec![
                    ("https_proxy", "http://proxy.corp.internal:8080".to_string()),
                    ("HTTPS_PROXY", "http://proxy.corp.internal:8080".to_string()),
                ],
            }
        );

        // Dead HTTPS_PROXY alongside live SOCKS ALL_PROXY -> queries OS proxy to backfill HTTPS.
        let os_http_url = format!("http://127.0.0.1:{os_port}");
        let env_dead_https_socks_all = vec![
            ("HTTPS_PROXY", format!("http://127.0.0.1:{dead_port}")),
            ("ALL_PROXY", format!("socks5h://127.0.0.1:{live_port}")),
        ];
        let plan_backfill_os = resolve_cli_proxy_plan_with(
            &env_dead_https_socks_all,
            &[],
            || Some(format!("{os_http_url}/")),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            plan_backfill_os.action,
            CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTPS_PROXY".to_string()],
                set_entries: vec![
                    ("https_proxy", os_http_url.clone()),
                    ("HTTPS_PROXY", os_http_url),
                ],
            }
        );
    }

    #[test]
    fn thread_local_override_applies_nests_and_restores_on_panic() {
        let clear_plan = CliProxyPlan {
            action: CliProxyAction::ClearProxyEnv,
        };
        let inject_plan = CliProxyPlan {
            action: CliProxyAction::InjectProxy {
                proxy_url: "http://127.0.0.1:7897".to_string(),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            },
        };

        with_proxy_plan_override(clear_plan.clone(), || {
            assert_eq!(resolve_cli_proxy_plan(), clear_plan);

            with_proxy_plan_override(inject_plan.clone(), || {
                assert_eq!(resolve_cli_proxy_plan(), inject_plan);
            });
            // Restores outer override after inner exits.
            assert_eq!(resolve_cli_proxy_plan(), clear_plan);

            // Restores outer override even when inner panics.
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_proxy_plan_override(inject_plan.clone(), || {
                    assert_eq!(resolve_cli_proxy_plan(), inject_plan);
                    panic!("simulated panic inside override");
                });
            }));
            assert!(res.is_err());
            assert_eq!(resolve_cli_proxy_plan(), clear_plan);
        });

        // After outer override exits, thread-local slot is cleared.
        assert!(PROXY_PLAN_OVERRIDE.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn fallback_proxy_plan_after_error_transitions_cleanly() {
        let (_os_listener, os_port) = bind_live_ipv4_port();
        let os_url = format!("http://127.0.0.1:{os_port}");

        // 1. Inherited IDE sandbox loopback proxy failed -> falls back to different reachable OS proxy.
        let ide_env = vec![("HTTPS_PROXY", "http://127.0.0.1:59718".to_string())];
        let fb_to_os = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::KeepInherited,
            },
            &ide_env,
            &[],
            || Some(format!("{os_url}/")),
            || Some("*.local".to_string()),
            is_proxy_url_reachable,
        );
        assert_eq!(
            fb_to_os,
            Some(CliProxyPlan {
                action: CliProxyAction::InjectProxy {
                    proxy_url: os_url.clone(),
                    no_proxy: Some("localhost,127.0.0.1,::1,*.local".to_string()),
                },
            })
        );

        // 2. Inherited proxy already matches OS proxy (no wildcard NO_PROXY) -> falls back to direct.
        let same_env = vec![("HTTPS_PROXY", os_url.clone())];
        let fb_same_to_direct = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::KeepInherited,
            },
            &same_env,
            &[],
            || Some(format!("{os_url}/")),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            fb_same_to_direct,
            Some(CliProxyPlan {
                action: CliProxyAction::ClearProxyEnv,
            })
        );

        // 3. Inherited proxy matches OS proxy, but NO_PROXY=* blocked it -> injects OS proxy with clean NO_PROXY.
        let wildcard_no_proxy = vec![("NO_PROXY", "*".to_string())];
        let fb_fix_wildcard = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::KeepInherited,
            },
            &same_env,
            &wildcard_no_proxy,
            || Some(format!("{os_url}/")),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            fb_fix_wildcard,
            Some(CliProxyPlan {
                action: CliProxyAction::InjectProxy {
                    proxy_url: os_url.clone(),
                    no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
                },
            })
        );

        // 4. Inherited proxy with no OS proxy -> falls back to ClearProxyEnv (direct).
        let fb_direct = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::KeepInherited,
            },
            &ide_env,
            &[],
            || None,
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            fb_direct,
            Some(CliProxyPlan {
                action: CliProxyAction::ClearProxyEnv,
            })
        );

        // 5. InjectProxy failed -> falls back to ClearProxyEnv (direct).
        let fb_inject = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::InjectProxy {
                    proxy_url: os_url,
                    no_proxy: None,
                },
            },
            &[],
            &[],
            || panic!("OS proxy detector should not be called after InjectProxy"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(
            fb_inject,
            Some(CliProxyPlan {
                action: CliProxyAction::ClearProxyEnv,
            })
        );

        // 6. ClearProxyEnv failed -> no further fallback.
        let fb_clear = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::ClearProxyEnv,
            },
            &ide_env,
            &[],
            || panic!("OS proxy detector should not be called after ClearProxyEnv"),
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(fb_clear, None);

        // 7. No inherited proxy & no OS proxy -> no fallback (already direct).
        let fb_none = fallback_proxy_plan_after_error_with(
            &CliProxyPlan {
                action: CliProxyAction::KeepInherited,
            },
            &[],
            &[],
            || None,
            || None,
            is_proxy_url_reachable,
        );
        assert_eq!(fb_none, None);
    }

    #[test]
    fn classifies_transient_network_errors_vs_auth_and_missing_cli_errors() {
        for err in [
            "error sending request for url (https://api.example.com)",
            "Timed out waiting for Codex CLI quota response (22s).",
            "Request timeout after 15s",
            "TCP connection refused (127.0.0.1:59718)",
            "connection reset by peer",
            "broken pipe while reading stdout",
            "Check network or proxy settings.",
            "DNS resolution error",
            "could not resolve host: api.anthropic.com",
            "unexpected EOF during TLS handshake",
            "transport_error: upstream closed",
            "SSL certificate problem",
            "HTTP 502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
            "TypeError: fetch failed",
            "ECONNREFUSED 127.0.0.1:7897",
            "ECONNRESET",
            "ETIMEDOUT",
            "Failed to fetch usage from upstream",
            "Transient network or rate-limit API error",
        ] {
            assert!(
                looks_like_transient_network_error(err),
                "expected transient network error for: {err}"
            );
        }

        for err in [
            "`agy` is not signed in. Open Terminal and run `agy` to complete official sign-in.",
            "Grok CLI is not logged in (401). Run `grok login` to sign in.",
            "Official `codex` CLI not found. Install Codex CLI or set the binary path in Settings.",
            "MiniMax CLI (`mmx`) is not signed in. Run `mmx auth login` in your terminal.",
            "Session expired, please run `claude login` to authenticate.",
            "Invalid JSON payload from CLI stdout",
        ] {
            assert!(
                !looks_like_transient_network_error(err),
                "expected non-transient error for: {err}"
            );
        }
    }

    #[test]
    fn applies_clear_sanitize_and_inject_plans_to_pty_command_builder() {
        // Clear removes all proxy env vars from the builder.
        let mut clear_cmd = CommandBuilder::new("agy");
        for key in PROXY_ENV_KEYS {
            clear_cmd.env(key, "http://127.0.0.1:59718");
        }
        CliProxyPlan {
            action: CliProxyAction::ClearProxyEnv,
        }
        .apply_to_pty_command(&mut clear_cmd);
        for key in PROXY_ENV_KEYS {
            assert!(
                clear_cmd.get_env(key).is_none(),
                "expected {key} to be cleared"
            );
        }

        // Sanitize removes dead keys, preserves live keys, and applies any backfill entries.
        let mut sanitize_cmd = CommandBuilder::new("agy");
        sanitize_cmd.env("HTTPS_PROXY", "http://127.0.0.1:59718");
        sanitize_cmd.env("HTTP_PROXY", "http://127.0.0.1:7897");
        CliProxyPlan {
            action: CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTPS_PROXY".to_string()],
                set_entries: vec![
                    ("https_proxy", "http://127.0.0.1:7897".to_string()),
                    ("HTTPS_PROXY", "http://127.0.0.1:7897".to_string()),
                ],
            },
        }
        .apply_to_pty_command(&mut sanitize_cmd);
        assert_eq!(
            sanitize_cmd.get_env("HTTPS_PROXY"),
            Some(OsStr::new("http://127.0.0.1:7897"))
        );
        assert_eq!(
            sanitize_cmd.get_env("https_proxy"),
            Some(OsStr::new("http://127.0.0.1:7897"))
        );
        assert_eq!(
            sanitize_cmd.get_env("HTTP_PROXY"),
            Some(OsStr::new("http://127.0.0.1:7897"))
        );

        // On case-sensitive environments (Unix), removing a dead lowercase key must preserve
        // a live uppercase sibling.
        #[cfg(not(windows))]
        {
            let mut case_cmd = CommandBuilder::new("agy");
            case_cmd.env("HTTPS_PROXY", "http://127.0.0.1:7897");
            case_cmd.env("https_proxy", "http://127.0.0.1:59718");
            CliProxyPlan {
                action: CliProxyAction::SanitizeProxyEnv {
                    remove_keys: vec!["https_proxy".to_string()],
                    set_entries: vec![],
                },
            }
            .apply_to_pty_command(&mut case_cmd);
            assert_eq!(
                case_cmd.get_env("HTTPS_PROXY"),
                Some(OsStr::new("http://127.0.0.1:7897"))
            );
            assert!(case_cmd.get_env("https_proxy").is_none());
        }

        // Inject sets all proxy vars + merged NO_PROXY when requested.
        let mut inject_cmd = CommandBuilder::new("agy");
        inject_cmd.env("HTTPS_PROXY", "http://127.0.0.1:59718");
        inject_cmd.env("NO_PROXY", "*");
        inject_cmd.env_remove("no_proxy");
        CliProxyPlan {
            action: CliProxyAction::InjectProxy {
                proxy_url: "http://127.0.0.1:7897".to_string(),
                no_proxy: Some("localhost,127.0.0.1,::1,*.local".to_string()),
            },
        }
        .apply_to_pty_command(&mut inject_cmd);
        for key in PROXY_ENV_KEYS {
            assert_eq!(
                inject_cmd.get_env(key),
                Some(OsStr::new("http://127.0.0.1:7897")),
                "expected {key} to be injected"
            );
        }
        assert_eq!(
            inject_cmd.get_env("NO_PROXY"),
            Some(OsStr::new("localhost,127.0.0.1,::1,*.local"))
        );
        assert_eq!(
            inject_cmd.get_env("no_proxy"),
            Some(OsStr::new("localhost,127.0.0.1,::1,*.local"))
        );

        // Inject with no_proxy = None preserves custom NO_PROXY.
        let mut keep_no_proxy_cmd = CommandBuilder::new("agy");
        keep_no_proxy_cmd.env("NO_PROXY", "corp.internal");
        CliProxyPlan {
            action: CliProxyAction::InjectProxy {
                proxy_url: "http://127.0.0.1:7897".to_string(),
                no_proxy: None,
            },
        }
        .apply_to_pty_command(&mut keep_no_proxy_cmd);
        assert_eq!(
            keep_no_proxy_cmd.get_env("NO_PROXY"),
            Some(OsStr::new("corp.internal"))
        );
    }

    fn std_cmd_env_entry<'a>(cmd: &'a Command, key: &str) -> Option<Option<&'a OsStr>> {
        cmd.get_envs().find_map(|(k, v)| {
            #[cfg(windows)]
            let matches = k.to_string_lossy().eq_ignore_ascii_case(key);
            #[cfg(not(windows))]
            let matches = k == OsStr::new(key);
            matches.then_some(v)
        })
    }

    #[test]
    fn applies_clear_sanitize_and_inject_plans_to_std_command() {
        let mut clear_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::ClearProxyEnv,
        }
        .apply_to_std_command(&mut clear_cmd);
        for key in PROXY_ENV_KEYS {
            assert_eq!(
                std_cmd_env_entry(&clear_cmd, key),
                Some(None),
                "expected std Command to explicitly remove {key}"
            );
        }

        let mut sanitize_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTP_PROXY".to_string()],
                set_entries: vec![],
            },
        }
        .apply_to_std_command(&mut sanitize_cmd);
        assert_eq!(std_cmd_env_entry(&sanitize_cmd, "HTTP_PROXY"), Some(None));
        assert_eq!(sanitize_cmd.get_envs().count(), 1);

        let mut sanitize_backfill_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::SanitizeProxyEnv {
                remove_keys: vec!["HTTPS_PROXY".to_string()],
                set_entries: vec![
                    ("https_proxy", "http://127.0.0.1:7897".to_string()),
                    ("HTTPS_PROXY", "http://127.0.0.1:7897".to_string()),
                ],
            },
        }
        .apply_to_std_command(&mut sanitize_backfill_cmd);
        assert_eq!(
            std_cmd_env_entry(&sanitize_backfill_cmd, "HTTPS_PROXY"),
            Some(Some(OsStr::new("http://127.0.0.1:7897")))
        );
        assert_eq!(
            std_cmd_env_entry(&sanitize_backfill_cmd, "https_proxy"),
            Some(Some(OsStr::new("http://127.0.0.1:7897")))
        );

        let mut inject_http_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::InjectProxy {
                proxy_url: "http://127.0.0.1:7897".to_string(),
                no_proxy: Some(DEFAULT_NO_PROXY.to_string()),
            },
        }
        .apply_to_std_command(&mut inject_http_cmd);
        for key in PROXY_ENV_KEYS {
            assert_eq!(
                std_cmd_env_entry(&inject_http_cmd, key),
                Some(Some(OsStr::new("http://127.0.0.1:7897"))),
                "expected std Command to inject {key}"
            );
        }
        assert_eq!(
            std_cmd_env_entry(&inject_http_cmd, "NO_PROXY"),
            Some(Some(OsStr::new(DEFAULT_NO_PROXY)))
        );
        assert_eq!(
            std_cmd_env_entry(&inject_http_cmd, "no_proxy"),
            Some(Some(OsStr::new(DEFAULT_NO_PROXY)))
        );

        // Defense in depth: even if a SOCKS URL reaches InjectProxy directly, it must never
        // populate HTTP_PROXY / HTTPS_PROXY.
        let mut inject_socks_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::InjectProxy {
                proxy_url: "socks5h://127.0.0.1:1080".to_string(),
                no_proxy: None,
            },
        }
        .apply_to_std_command(&mut inject_socks_cmd);
        for key in HTTP_ONLY_PROXY_ENV_KEYS {
            assert_eq!(
                std_cmd_env_entry(&inject_socks_cmd, key),
                Some(None),
                "expected {key} to be removed for SOCKS proxy"
            );
        }
        assert_eq!(
            std_cmd_env_entry(&inject_socks_cmd, "ALL_PROXY"),
            Some(Some(OsStr::new("socks5h://127.0.0.1:1080")))
        );

        let mut keep_cmd = Command::new("codex");
        CliProxyPlan {
            action: CliProxyAction::KeepInherited,
        }
        .apply_to_std_command(&mut keep_cmd);
        assert_eq!(keep_cmd.get_envs().count(), 0);
    }
}
