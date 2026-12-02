//! Validated runtime configuration. Built once at startup; invalid values fail fast.

use std::path::PathBuf;
use std::time::Duration;

use crate::error::{Error, ErrorCode, Result};

/// Hard ceiling for code size: one UDP datagram (64 KiB) minus OSC framing and our wrapper.
/// Programs above one UDP datagram are sent via a file (`run_file`); this caps memory and disk.
pub const MAX_CODE_BYTES_LIMIT: usize = 4 * 1024 * 1024;

/// `Debug` is implemented by hand to keep the token out of logs.
#[derive(Clone)]
pub struct Config {
    /// Sonic Pi's user directory (normally `~/.sonic-pi`); holds `log/`.
    pub sonic_pi_home: PathBuf,
    /// Sonic Pi application root (macOS: the `.app` bundle). Used to find its bundled Ruby.
    pub sonic_pi_app: Option<PathBuf>,
    /// Explicit spider port + token. Disables automatic discovery when set.
    pub endpoint_override: Option<(u16, i32)>,
    /// Scan process arguments for the spider runtime (Unix only).
    pub process_scan: bool,
    /// How long to wait for Sonic Pi to acknowledge that code started.
    pub ack_timeout: Duration,
    pub max_code_bytes: usize,
    /// Skip the host-access guard rail in `sonic_pi_run`. See SECURITY.md.
    pub allow_unrestricted_ruby: bool,
    /// Where saved compositions and recordings live.
    pub data_dir: PathBuf,
}

/// Raw, unvalidated settings as they come from CLI flags / environment.
#[derive(Clone, Default)]
pub struct RawConfig {
    pub sonic_pi_home: Option<PathBuf>,
    pub sonic_pi_app: Option<PathBuf>,
    pub spider_port: Option<u32>,
    pub token: Option<i64>,
    pub no_process_scan: bool,
    pub ack_timeout_ms: u64,
    pub max_code_bytes: usize,
    pub allow_unrestricted_ruby: bool,
    pub data_dir: Option<PathBuf>,
}

/// Platform data directory for sonic-pi-mcp.
fn default_data_dir(home: &std::path::Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/sonic-pi-mcp")
    } else if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.to_path_buf())
            .join("sonic-pi-mcp")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("sonic-pi-mcp")
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("sonic_pi_home", &self.sonic_pi_home)
            .field("sonic_pi_app", &self.sonic_pi_app)
            .field(
                "endpoint_override",
                &self.endpoint_override.map(|(port, _)| (port, "<redacted>")),
            )
            .field("process_scan", &self.process_scan)
            .field("ack_timeout", &self.ack_timeout)
            .field("max_code_bytes", &self.max_code_bytes)
            .field("allow_unrestricted_ruby", &self.allow_unrestricted_ruby)
            .field("data_dir", &self.data_dir)
            .finish()
    }
}

impl Config {
    pub fn from_raw(raw: RawConfig) -> Result<Self> {
        let invalid = |msg: String| Error::new(ErrorCode::ConfigInvalid, msg);

        let data_dir = match raw.data_dir {
            Some(d) => d,
            None => default_data_dir(&std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))),
        };
        let sonic_pi_home = match raw.sonic_pi_home {
            Some(p) => p,
            None => std::env::home_dir()
                .ok_or_else(|| {
                    invalid("cannot determine home directory; pass --sonic-pi-home".into())
                })?
                .join(".sonic-pi"),
        };

        let endpoint_override = match (raw.spider_port, raw.token) {
            (None, None) => None,
            (Some(port), Some(token)) => {
                let port = u16::try_from(port)
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| {
                        invalid(format!(
                            "--spider-port {port} is not a valid port (1-65535)"
                        ))
                    })?;
                let token = i32::try_from(token)
                    .map_err(|_| invalid("--token must fit in a signed 32-bit integer".into()))?;
                Some((port, token))
            }
            _ => {
                return Err(invalid(
                    "--spider-port and --token must be given together".into(),
                ));
            }
        };

        if !(200..=30_000).contains(&raw.ack_timeout_ms) {
            return Err(invalid(format!(
                "--ack-timeout-ms {} must be 200-30000",
                raw.ack_timeout_ms
            )));
        }
        if !(1..=MAX_CODE_BYTES_LIMIT).contains(&raw.max_code_bytes) {
            return Err(invalid(format!(
                "--max-code-bytes {} must be 1-{MAX_CODE_BYTES_LIMIT}",
                raw.max_code_bytes
            )));
        }

        Ok(Self {
            sonic_pi_home,
            sonic_pi_app: raw.sonic_pi_app,
            endpoint_override,
            process_scan: !raw.no_process_scan,
            ack_timeout: Duration::from_millis(raw.ack_timeout_ms),
            max_code_bytes: raw.max_code_bytes,
            allow_unrestricted_ruby: raw.allow_unrestricted_ruby,
            data_dir,
        })
    }

    pub fn log_dir(&self) -> PathBuf {
        self.sonic_pi_home.join("log")
    }

    /// Candidate Sonic Pi installations, most specific first.
    pub fn app_candidates(&self) -> Vec<PathBuf> {
        if let Some(app) = &self.sonic_pi_app {
            return vec![app.clone()];
        }
        let mut v = Vec::new();
        if cfg!(target_os = "macos") {
            v.push(PathBuf::from("/Applications/Sonic Pi.app"));
            if let Some(home) = std::env::home_dir() {
                v.push(home.join("Applications/Sonic Pi.app"));
            }
        } else if cfg!(target_os = "windows") {
            v.push(PathBuf::from(r"C:\Program Files\Sonic Pi"));
        } else {
            v.push(PathBuf::from("/opt/sonic-pi"));
            v.push(PathBuf::from("/usr/lib/sonic-pi"));
        }
        v
    }

    /// The directory inside an installation that holds `app/` and `etc/`
    /// (macOS: `Sonic Pi.app/Contents/Resources`; elsewhere the install dir itself).
    pub fn resources_root(app: &std::path::Path) -> PathBuf {
        if cfg!(target_os = "macos") {
            app.join("Contents/Resources")
        } else {
            app.to_path_buf()
        }
    }

    /// First installation that has Sonic Pi's bundled Ruby, as (resources root, ruby path).
    pub fn installation(&self) -> Option<(PathBuf, PathBuf)> {
        let exe = if cfg!(target_os = "windows") {
            "ruby.exe"
        } else {
            "ruby"
        };
        self.app_candidates().into_iter().find_map(|app| {
            let root = Self::resources_root(&app);
            let ruby = root.join("app/server/native/ruby/bin").join(exe);
            ruby.is_file().then_some((root, ruby))
        })
    }

    /// Path to Sonic Pi's bundled Ruby interpreter inside an installation, if present.
    pub fn bundled_ruby(&self) -> Option<PathBuf> {
        self.installation().map(|(_, ruby)| ruby)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> RawConfig {
        RawConfig {
            sonic_pi_home: Some("/tmp/x".into()),
            ack_timeout_ms: 3000,
            max_code_bytes: 32_768,
            ..Default::default()
        }
    }

    #[test]
    fn defaults_are_valid() {
        let c = Config::from_raw(raw()).unwrap();
        assert!(c.process_scan);
        assert!(c.endpoint_override.is_none());
    }

    #[test]
    fn port_and_token_must_come_together() {
        let r = RawConfig {
            spider_port: Some(4557),
            ..raw()
        };
        assert_eq!(
            Config::from_raw(r).unwrap_err().code,
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn negative_token_is_valid() {
        let r = RawConfig {
            spider_port: Some(4557),
            token: Some(-1_122_311_793),
            ..raw()
        };
        assert_eq!(
            Config::from_raw(r).unwrap().endpoint_override,
            Some((4557, -1_122_311_793))
        );
    }

    #[test]
    fn rejects_out_of_range_values() {
        for r in [
            RawConfig {
                spider_port: Some(0),
                token: Some(1),
                ..raw()
            },
            RawConfig {
                spider_port: Some(70_000),
                token: Some(1),
                ..raw()
            },
            RawConfig {
                spider_port: Some(1),
                token: Some(i64::MAX),
                ..raw()
            },
            RawConfig {
                ack_timeout_ms: 10,
                ..raw()
            },
            RawConfig {
                max_code_bytes: 0,
                ..raw()
            },
            RawConfig {
                max_code_bytes: MAX_CODE_BYTES_LIMIT + 1,
                ..raw()
            },
        ] {
            assert_eq!(
                Config::from_raw(r).unwrap_err().code,
                ErrorCode::ConfigInvalid
            );
        }
    }
}
