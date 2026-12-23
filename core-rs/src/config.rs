//! Process configuration, read from the environment at startup.
//! Source-available, All Rights Reserved (see LICENSE).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

/// Default key file used for UI-managed HA token encryption: `<db_path>.key`.
/// Generated with mode 0600 on first start when `CASTELLAN_SECRET_KEY` is unset.
pub fn default_secret_key_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".key");
    PathBuf::from(name)
}

fn read_or_create_secret_key_file(path: &Path) -> Result<Zeroizing<[u8; 32]>, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!("cannot create key directory {}: {err}", parent.display())
            })?;
        }
    }
    // Write a fresh 0600 key to a private temp file first, then link it into
    // place atomically: concurrent first starts either install one complete key
    // or observe the winner's complete file, never a partially written one.
    let mut temp_path = path.as_os_str().to_os_string();
    temp_path.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        crate::secrets::generate_master_key().as_ref()[0]
    ));
    let temp_path = PathBuf::from(temp_path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp_path).map_err(|err| {
        format!(
            "cannot create token key temp file {}: {err}",
            temp_path.display()
        )
    })?;
    let key = crate::secrets::generate_master_key();
    let encoded = crate::secrets::master_key_hex(&key);
    let write_result = {
        use std::io::Write;
        file.write_all(encoded.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.sync_all())
    };
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!(
            "cannot write token key temp file {}: {err}",
            temp_path.display()
        ));
    }
    match std::fs::hard_link(&temp_path, path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!(
                "cannot install token key file {}: {err}",
                path.display()
            ));
        }
    }
    let _ = std::fs::remove_file(&temp_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|err| format!("cannot read token key file {}: {err}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "token key file {} must not be readable by group/others (mode {:o}; expected 0600)",
                path.display(),
                mode
            ));
        }
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read token key file {}: {err}", path.display()))?;
    crate::secrets::parse_master_key_hex(&raw)
        .map_err(|reason| format!("token key file {} is invalid: {reason}", path.display()))
}

/// Resolve the token encryption key from `CASTELLAN_SECRET_KEY` (64 hex chars)
/// or a key file (`CASTELLAN_SECRET_KEY_FILE`, default `<db_path>.key`). When
/// neither exists the key file is generated once with mode 0600.
fn load_token_key(
    db_path: &Path,
    env_key: Option<String>,
    env_file: Option<String>,
) -> Result<Zeroizing<[u8; 32]>, String> {
    if let Some(raw) = env_key.filter(|v| !v.trim().is_empty()) {
        return crate::secrets::parse_master_key_hex(&raw);
    }
    let path = env_file
        .filter(|v| !v.trim().is_empty())
        .map(|v| PathBuf::from(v.trim()))
        .unwrap_or_else(|| default_secret_key_path(db_path));
    read_or_create_secret_key_file(&path)
}

#[derive(Clone)]
pub struct Config {
    /// Address the HTTP server listens on (`CASTELLAN_BIND`, default `0.0.0.0:8080`).
    pub bind: SocketAddr,
    /// SQLite database file (`CASTELLAN_DB`, default `castellan.db`).
    pub db_path: PathBuf,
    /// Session lifetime in seconds (`CASTELLAN_SESSION_TTL_HOURS`, default 168 = 7 days).
    pub session_ttl_secs: i64,
    /// Add the `Secure` attribute to the session cookie (`CASTELLAN_COOKIE_SECURE`,
    /// default true; set to `false` only for local plain-HTTP development).
    pub cookie_secure: bool,
    /// Background sync interval in seconds (`CASTELLAN_SYNC_SECONDS`, 10..=86400, default 60).
    pub sync_seconds: u64,
    /// Enable the background sync loop (`CASTELLAN_NO_LOOP=1` disables it).
    pub sync_enabled: bool,
    /// Operator allowlist of environment variable names that site records may
    /// reference as `token_env` (`CASTELLAN_TOKEN_ENVS`, comma-separated).
    /// Empty means no token variable can be used: env vars not on this list
    /// are never read, so a site cannot exfiltrate unrelated process secrets.
    pub allowed_token_envs: Vec<String>,
    /// Optional first-run admin bootstrap (`CASTELLAN_ADMIN_USERNAME` +
    /// `CASTELLAN_ADMIN_PASSWORD`). Used only while the users table is empty.
    /// The password is never stored in plaintext and never logged.
    pub bootstrap_admin: Option<(String, String)>,
    /// Host header allowlist used to reject DNS-rebinding requests
    /// (`CASTELLAN_ALLOWED_HOSTS`, comma-separated host[:port]). Defaults to
    /// loopback names (plus a concrete bind IP) so a browser cannot reach the
    /// API through an attacker-controlled hostname; deployments behind a
    /// proxy must list their public hostname explicitly.
    pub allowed_hosts: Vec<String>,
    /// AES-256-GCM key sealing UI-managed Home Assistant tokens at rest.
    /// Loaded from `CASTELLAN_SECRET_KEY`, `CASTELLAN_SECRET_KEY_FILE` or the
    /// auto-generated `<db_path>.key` file; never logged or serialized.
    pub(crate) token_key: Zeroizing<[u8; 32]>,
}

/// Custom `Debug` so a `{:?}` of the config can never print the bootstrap
/// admin password.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("bind", &self.bind)
            .field("db_path", &self.db_path)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .field("cookie_secure", &self.cookie_secure)
            .field("sync_seconds", &self.sync_seconds)
            .field("sync_enabled", &self.sync_enabled)
            .field("allowed_token_envs", &self.allowed_token_envs)
            .field(
                "bootstrap_admin",
                &self.bootstrap_admin.as_ref().map(|(user, _)| user.as_str()),
            )
            .field("allowed_hosts", &self.allowed_hosts)
            .field("token_key", &"[redacted]")
            .finish()
    }
}

/// Prefixes that are never allowed as site token variables, whether listed in
/// `CASTELLAN_TOKEN_ENVS` or not.
pub const RESERVED_ENV_PREFIXES: [&str; 5] = ["CASTELLAN_", "LD_", "DYLD_", "AWS_", "GITHUB_"];
/// Exact variable names that are never allowed as site token variables.
pub const RESERVED_ENV_NAMES: [&str; 17] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "HOSTNAME",
    "TMPDIR",
    "PWD",
    "TERM",
    "LANG",
    "LC_ALL",
    "SSH_AUTH_SOCK",
    "GNUPGHOME",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "CARGO_HOME",
    "RUSTUP_HOME",
];

/// True if `name` is a reserved Castellan/system variable (prefix `RUST` or
/// `CARGO` included so Rust toolchain variables cannot be selected).
pub fn is_reserved_env_name(name: &str) -> bool {
    RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || name.starts_with("RUST")
        || name.starts_with("CARGO")
        || RESERVED_ENV_NAMES.contains(&name)
}

/// A site token variable name must be well formed (A-Z, 0-9, _; 1-80 chars,
/// not starting with a digit) and not reserved.
pub fn well_formed_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=80).contains(&bytes.len())
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

pub fn validate_token_env_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if !well_formed_env_name(name) || is_reserved_env_name(name) {
        return Err(
            "token_env must be an environment variable name (A-Z, 0-9, _) that is not a reserved Castellan or system variable"
                .to_string(),
        );
    }
    Ok(name.to_string())
}

pub fn default_allowed_hosts(bind: SocketAddr) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "[::1]".to_string(),
    ];
    if !bind.ip().is_unspecified() {
        // Host headers and `split_host_port` represent IPv6 literals in
        // brackets, so a concrete IPv6 bind address must be allowlisted in
        // bracket form too (`[2001:db8::5]`, not `2001:db8::5`).
        let ip = match bind.ip() {
            IpAddr::V6(ip) => format!("[{ip}]"),
            IpAddr::V4(ip) => ip.to_string(),
        };
        if !hosts.iter().any(|h| h == &ip) {
            hosts.push(ip);
        }
    }
    hosts
}

/// Pick the loopback address the `healthcheck` subcommand connects to. A
/// wildcard IPv4 listener is reached on 127.0.0.1 and a wildcard IPv6 listener
/// (`[::]`) must be reached on `[::1]`, not an IPv4 loopback address.
pub fn healthcheck_connect_ip(bind: SocketAddr) -> IpAddr {
    match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    }
}

/// Pick the Host header used by the `healthcheck` subcommand. The Host
/// allowlist middleware rejects `localhost` when `CASTELLAN_ALLOWED_HOSTS` is
/// configured for a reverse-proxy hostname, so the probe must present the
/// first configured allowlist entry (or `localhost` when defaults apply).
pub fn healthcheck_host(allowed_hosts_env: Option<&str>) -> Result<String, String> {
    if let Some(raw) = allowed_hosts_env {
        for item in raw.split(',') {
            let name = item.trim();
            if !name.is_empty() {
                return validate_allowed_host(name);
            }
        }
    }
    Ok("localhost".to_string())
}

fn validate_allowed_host(raw: &str) -> Result<String, String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 255
        || host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '/' || c == '@')
    {
        return Err("CASTELLAN_ALLOWED_HOSTS entries must be host[:port] names".to_string());
    }
    Ok(host)
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let raw_bind =
            std::env::var("CASTELLAN_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
        let bind: SocketAddr = raw_bind
            .parse()
            .map_err(|_| format!("CASTELLAN_BIND is not a host:port socket address: {raw_bind}"))?;

        let db_path = PathBuf::from(
            std::env::var("CASTELLAN_DB").unwrap_or_else(|_| "castellan.db".to_string()),
        );

        let ttl_hours: i64 = match std::env::var("CASTELLAN_SESSION_TTL_HOURS") {
            Ok(v) => v.trim().parse().map_err(|_| {
                "CASTELLAN_SESSION_TTL_HOURS must be an integer (hours)".to_string()
            })?,
            Err(_) => 168,
        };
        if !(1..=720).contains(&ttl_hours) {
            return Err(
                "CASTELLAN_SESSION_TTL_HOURS must be between 1 and 720 (30 days)".to_string(),
            );
        }

        let cookie_secure = match std::env::var("CASTELLAN_COOKIE_SECURE") {
            Ok(v) => !matches!(v.trim(), "0" | "false" | "FALSE" | "no" | "NO"),
            Err(_) => true,
        };

        let username = std::env::var("CASTELLAN_ADMIN_USERNAME")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let password_file = std::env::var("CASTELLAN_ADMIN_PASSWORD_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let password_env = std::env::var("CASTELLAN_ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.is_empty());
        if password_env.is_some() && password_file.is_some() {
            return Err(
                "set either CASTELLAN_ADMIN_PASSWORD or CASTELLAN_ADMIN_PASSWORD_FILE, not both"
                    .to_string(),
            );
        }
        let password = match (password_env, password_file) {
            (Some(p), _) => Some(p),
            // Read a one-line secret from a mounted file (e.g. /run/secrets/...),
            // so the password never appears in the container environment.
            (None, Some(path)) => {
                let raw = std::fs::read_to_string(path.trim())
                    .map_err(|err| format!("cannot read CASTELLAN_ADMIN_PASSWORD_FILE: {err}"))?;
                let secret = raw.trim_end_matches(['\r', '\n']).to_string();
                if secret.is_empty() {
                    return Err("CASTELLAN_ADMIN_PASSWORD_FILE is empty".to_string());
                }
                Some(secret)
            }
            (None, None) => None,
        };
        let bootstrap_admin = match (username, password) {
            (Some(u), Some(p)) => Some((u, p)),
            (Some(_), None) => {
                return Err(
                    "CASTELLAN_ADMIN_USERNAME is set but CASTELLAN_ADMIN_PASSWORD is missing"
                        .to_string(),
                )
            }
            (None, Some(_)) => {
                return Err(
                    "CASTELLAN_ADMIN_PASSWORD is set but CASTELLAN_ADMIN_USERNAME is missing"
                        .to_string(),
                )
            }
            (None, None) => None,
        };

        let sync_seconds: u64 = match std::env::var("CASTELLAN_SYNC_SECONDS") {
            Ok(v) => v
                .trim()
                .parse()
                .map_err(|_| "CASTELLAN_SYNC_SECONDS must be an integer (seconds)".to_string())?,
            Err(_) => 60,
        };
        let sync_seconds = sync_seconds.clamp(10, 86_400);
        let sync_enabled = std::env::var("CASTELLAN_NO_LOOP")
            .map(|v| v.trim() != "1")
            .unwrap_or(true);

        let allowed_token_envs = match std::env::var("CASTELLAN_TOKEN_ENVS") {
            Ok(raw) => {
                let mut out = Vec::new();
                for item in raw.split(',') {
                    let name = item.trim();
                    if name.is_empty() {
                        continue;
                    }
                    if let Err(reason) = validate_token_env_name(name) {
                        return Err(format!(
                            "CASTELLAN_TOKEN_ENVS contains an invalid or reserved variable name: {name}: {reason}"
                        ));
                    }
                    if !out.iter().any(|existing| existing == name) {
                        out.push(name.to_string());
                    }
                }
                out
            }
            Err(_) => Vec::new(),
        };

        let allowed_hosts = match std::env::var("CASTELLAN_ALLOWED_HOSTS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let mut out = Vec::new();
                for item in raw.split(',') {
                    let name = item.trim();
                    if name.is_empty() {
                        continue;
                    }
                    let normalized = validate_allowed_host(name)?;
                    if !out.iter().any(|existing| existing == &normalized) {
                        out.push(normalized);
                    }
                }
                if out.is_empty() {
                    default_allowed_hosts(bind)
                } else {
                    out
                }
            }
            Ok(_) | Err(_) => default_allowed_hosts(bind),
        };

        let token_key = load_token_key(
            &db_path,
            std::env::var("CASTELLAN_SECRET_KEY").ok(),
            std::env::var("CASTELLAN_SECRET_KEY_FILE").ok(),
        )?;
        Ok(Self {
            bind,
            db_path,
            session_ttl_secs: ttl_hours.saturating_mul(3600),
            cookie_secure,
            sync_seconds,
            sync_enabled,
            allowed_token_envs,
            bootstrap_admin,
            allowed_hosts,
            token_key,
        })
    }

    pub fn for_tests(db_path: impl Into<PathBuf>) -> Self {
        let db_path: PathBuf = db_path.into();
        let bind: SocketAddr = "127.0.0.1:0".parse().expect("valid literal address");
        // Fixed in-memory test key: no key-file races or stray files beside test DBs.
        let token_key = Zeroizing::new([0x5au8; 32]);
        Self {
            bind,
            db_path,
            session_ttl_secs: 3600,
            cookie_secure: true,
            sync_seconds: 60,
            sync_enabled: false,
            allowed_token_envs: Vec::new(),
            bootstrap_admin: None,
            allowed_hosts: default_allowed_hosts(bind),
            token_key,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        default_allowed_hosts, healthcheck_connect_ip, healthcheck_host, validate_allowed_host,
        validate_token_env_name,
    };

    #[test]
    fn healthcheck_host_tracks_configured_allowlist() {
        assert_eq!(healthcheck_host(None).unwrap(), "localhost");
        assert_eq!(healthcheck_host(Some("")).unwrap(), "localhost");
        assert_eq!(healthcheck_host(Some(" , ")).unwrap(), "localhost");
        assert_eq!(
            healthcheck_host(Some(" Castellan.Example , localhost")).unwrap(),
            "castellan.example"
        );
        assert_eq!(
            healthcheck_host(Some("castellan.example:8443")).unwrap(),
            "castellan.example:8443"
        );
        assert!(healthcheck_host(Some("bad\r\nhost")).is_err());
    }

    #[test]
    fn healthcheck_connect_ip_uses_matching_loopback_for_wildcards() {
        assert_eq!(
            healthcheck_connect_ip("0.0.0.0:8080".parse().unwrap()),
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            healthcheck_connect_ip("[::]:8080".parse().unwrap()),
            "::1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            healthcheck_connect_ip("127.0.0.1:8080".parse().unwrap()),
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            healthcheck_connect_ip("[::1]:8080".parse().unwrap()),
            "::1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            healthcheck_connect_ip("[2001:db8::5]:8080".parse().unwrap()),
            "2001:db8::5".parse::<std::net::IpAddr>().unwrap()
        );
    }

    #[test]
    fn allowed_hosts_defaults_and_validation() {
        let hosts = default_allowed_hosts("127.0.0.1:8080".parse().unwrap());
        assert!(hosts.iter().any(|h| h == "localhost"));
        assert!(hosts.iter().any(|h| h == "127.0.0.1"));
        let hosts = default_allowed_hosts("10.0.0.5:8080".parse().unwrap());
        assert!(hosts.iter().any(|h| h == "10.0.0.5"));
        // IPv6 binds are represented with brackets in Host/split_host_port so
        // the default allowlist must contain the bracketed literal.
        let hosts = default_allowed_hosts("[2001:db8::5]:8080".parse().unwrap());
        assert!(hosts.iter().any(|h| h == "[2001:db8::5]"), "{hosts:?}");
        assert!(!hosts.iter().any(|h| h == "2001:db8::5"));
        let hosts = default_allowed_hosts("[::]:8080".parse().unwrap());
        assert!(hosts.iter().any(|h| h == "[::1]"), "{hosts:?}");
        assert!(!hosts.iter().any(|h| h == "[::]"));
        let hosts = default_allowed_hosts("[::1]:8080".parse().unwrap());
        assert_eq!(
            hosts.iter().filter(|h| h.as_str() == "[::1]").count(),
            1,
            "{hosts:?}"
        );
        assert_eq!(
            validate_allowed_host(" Castellan.Example. ").unwrap(),
            "castellan.example"
        );
        assert_eq!(
            validate_allowed_host("localhost:8080").unwrap(),
            "localhost:8080"
        );
        for bad in ["", "bad/host", "user@host", "has space", "x\ny"] {
            assert!(validate_allowed_host(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn token_env_names_are_trimmed_and_validated() {
        assert_eq!(
            validate_token_env_name(" HA_HOME_TOKEN ").unwrap(),
            "HA_HOME_TOKEN"
        );
        assert!(validate_token_env_name("ha_token").is_err());
        assert!(validate_token_env_name("").is_err());
        assert!(validate_token_env_name("1_TOKEN").is_err());
        assert!(validate_token_env_name(&"A".repeat(81)).is_err());
    }

    #[test]
    fn reserved_names_are_rejected_everywhere() {
        for name in [
            "PATH",
            "HOME",
            "SSH_AUTH_SOCK",
            "GNUPGHOME",
            "RUST_LOG",
            "CARGO_HOME",
            "CASTELLAN_DB",
            "LD_PRELOAD",
            "DYLD_FOO",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
        ] {
            assert!(
                validate_token_env_name(name).is_err(),
                "{name} must be reserved"
            );
        }
    }
}
