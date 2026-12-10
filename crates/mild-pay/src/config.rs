//! Settings from the environment (or `.env`).
//!
//! | variable | meaning | default |
//! |---|---|---|
//! | `DATABASE_URL` | see [`db::connect_from_env`](crate::db::connect_from_env) | `./mild_pay.db` |
//! | `GATEWAY_PRIMARY` | `gateway.primary`: `midtrans` or `xendit` | none (checkout disabled) |
//! | `GATEWAY_FALLBACK` | `gateway.fallback` | none |
//! | `MIDTRANS_SERVER_KEY` | enables Midtrans | |
//! | `MIDTRANS_PRODUCTION` | `true` for live Midtrans hosts | `false` (sandbox) |
//! | `MIDTRANS_API_URL`, `MIDTRANS_SNAP_URL` | override hosts (tests, proxies) | |
//! | `XENDIT_SECRET_KEY` + `XENDIT_CALLBACK_TOKEN` | enable Xendit | |
//! | `XENDIT_API_URL` | override host | `https://api.xendit.co` |
//! | `RECONCILE_PENDING_AFTER_SECS` | check PENDING payments older than this | `600` |
//! | `RECONCILE_INTERVAL_SECS` | pause between reconcile runs | `60` |
//! | `SUBSCRIPTIONS_INTERVAL_SECS` | pause between subscription runs | `60` |
//! | `SUBSCRIPTION_RETRY_DAYS` | dunning retries, local days after a period starts | `1,3,5` |
//! | `SUBSCRIPTION_GRACE_DAYS` | an unpaid period ends the subscription after | `7` |
//! | `BIND_ADDR` | webhook listener | `127.0.0.1:8080` |

use std::net::SocketAddr;
use std::time::Duration;

use crate::checkout::GatewayConfig;
use crate::gateway::{GatewayError, Gateways};
use crate::midtrans::{self, MidtransConfig, MidtransGateway};
use crate::reconcile::ReconcileConfig;
#[cfg(feature = "subscription")]
use crate::subscription::SubscriptionConfig;
use crate::xendit::{self, XenditConfig, XenditGateway};

/// Midtrans settings read from the environment.
#[derive(Debug, Clone)]
pub struct MidtransSettings {
    /// The server key.
    pub config: MidtransConfig,
    /// Core API host (sandbox or production, or `MIDTRANS_API_URL`).
    pub api_url: String,
    /// Snap host (sandbox or production, or `MIDTRANS_SNAP_URL`).
    pub snap_url: String,
}

/// Xendit settings read from the environment.
#[derive(Debug, Clone)]
pub struct XenditSettings {
    /// The secret key and callback token.
    pub config: XenditConfig,
    /// API host (`XENDIT_API_URL`, default `https://api.xendit.co`).
    pub api_url: String,
}

/// Everything the `mild-pay` command needs; see the module docs for the variables.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// `None` when `GATEWAY_PRIMARY` is unset (no checkouts).
    pub gateway: Option<GatewayConfig>,
    /// Midtrans, when `MIDTRANS_SERVER_KEY` is set.
    pub midtrans: Option<MidtransSettings>,
    /// Xendit, when `XENDIT_SECRET_KEY` and `XENDIT_CALLBACK_TOKEN` are set.
    pub xendit: Option<XenditSettings>,
    /// Reconciliation settings (`RECONCILE_PENDING_AFTER_SECS`).
    pub reconcile: ReconcileConfig,
    /// Pause between reconcile runs (`RECONCILE_INTERVAL_SECS`).
    pub reconcile_interval: Duration,
    /// Dunning schedule (`SUBSCRIPTION_RETRY_DAYS`, `SUBSCRIPTION_GRACE_DAYS`).
    #[cfg(feature = "subscription")]
    pub subscriptions: SubscriptionConfig,
    /// Pause between subscription runs (`SUBSCRIPTIONS_INTERVAL_SECS`).
    #[cfg(feature = "subscription")]
    pub subscriptions_interval: Duration,
    /// Where `mild-pay serve` listens (`BIND_ADDR`).
    pub bind: SocketAddr,
}

/// An invalid or inconsistent setting; the message names the variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "configuration: {}", self.0)
    }
}

impl std::error::Error for ConfigError {}

impl AppConfig {
    /// Reads the settings from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env), reading variables through `get`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |k: &str| {
            get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let secs = |k: &str, default: u64| -> Result<Duration, ConfigError> {
            match get(k) {
                None => Ok(Duration::from_secs(default)),
                Some(v) => v.parse::<u64>().map(Duration::from_secs).map_err(|_| {
                    ConfigError(format!("{k} must be a whole number of seconds, got {v:?}"))
                }),
            }
        };

        let midtrans = get("MIDTRANS_SERVER_KEY").map(|key| {
            let production = matches!(
                get("MIDTRANS_PRODUCTION").as_deref(),
                Some("true" | "1" | "yes")
            );
            let (api, snap) = if production {
                (midtrans::PRODUCTION_URL, midtrans::PRODUCTION_SNAP_URL)
            } else {
                (midtrans::SANDBOX_URL, midtrans::SANDBOX_SNAP_URL)
            };
            MidtransSettings {
                config: MidtransConfig::new(key),
                api_url: get("MIDTRANS_API_URL").unwrap_or_else(|| api.to_owned()),
                snap_url: get("MIDTRANS_SNAP_URL").unwrap_or_else(|| snap.to_owned()),
            }
        });

        let xendit = match (get("XENDIT_SECRET_KEY"), get("XENDIT_CALLBACK_TOKEN")) {
            (Some(key), Some(token)) => Some(XenditSettings {
                config: XenditConfig::new(key, token),
                api_url: get("XENDIT_API_URL").unwrap_or_else(|| xendit::API_URL.to_owned()),
            }),
            (None, None) => None,
            _ => {
                return Err(ConfigError(
                    "XENDIT_SECRET_KEY and XENDIT_CALLBACK_TOKEN must be set together".into(),
                ));
            }
        };

        let configured = |p: &str| match p {
            midtrans::PROVIDER => midtrans.is_some(),
            xendit::PROVIDER => xendit.is_some(),
            _ => false,
        };
        let gateway = match get("GATEWAY_PRIMARY") {
            None => {
                if get("GATEWAY_FALLBACK").is_some() {
                    return Err(ConfigError(
                        "GATEWAY_FALLBACK is set but GATEWAY_PRIMARY is not".into(),
                    ));
                }
                None
            }
            Some(primary) => {
                let fallback = get("GATEWAY_FALLBACK");
                for (name, p) in [
                    ("GATEWAY_PRIMARY", Some(&primary)),
                    ("GATEWAY_FALLBACK", fallback.as_ref()),
                ] {
                    if let Some(p) = p
                        && !configured(p)
                    {
                        return Err(ConfigError(format!(
                            "{name}={p:?}, but that gateway is not configured (use midtrans or xendit and set its keys)"
                        )));
                    }
                }
                if fallback.as_ref() == Some(&primary) {
                    return Err(ConfigError(
                        "GATEWAY_FALLBACK must differ from GATEWAY_PRIMARY".into(),
                    ));
                }
                Some(GatewayConfig { primary, fallback })
            }
        };

        let reconcile = ReconcileConfig {
            pending_after: secs("RECONCILE_PENDING_AFTER_SECS", 600)?,
            ..ReconcileConfig::default()
        };
        let reconcile_interval = secs("RECONCILE_INTERVAL_SECS", 60)?;
        #[cfg(feature = "subscription")]
        let (subscriptions, subscriptions_interval) = {
            let subscriptions_interval = secs("SUBSCRIPTIONS_INTERVAL_SECS", 60)?;
            let mut subscriptions = SubscriptionConfig::default();
            if let Some(v) = get("SUBSCRIPTION_RETRY_DAYS") {
                let days: Vec<u32> = v
                    .split(',')
                    .map(|d| d.trim().parse())
                    .collect::<Result<_, _>>()
                    .map_err(|_| {
                        ConfigError(format!(
                            "SUBSCRIPTION_RETRY_DAYS must be like 1,3,5, got {v:?}"
                        ))
                    })?;
                subscriptions.retry_days = days.try_into().map_err(|_| {
                    ConfigError(format!(
                        "SUBSCRIPTION_RETRY_DAYS needs exactly 3 days, got {v:?}"
                    ))
                })?;
            }
            if let Some(v) = get("SUBSCRIPTION_GRACE_DAYS") {
                subscriptions.grace_days = v.parse().map_err(|_| {
                    ConfigError(format!(
                        "SUBSCRIPTION_GRACE_DAYS must be a number, got {v:?}"
                    ))
                })?;
            }
            (subscriptions, subscriptions_interval)
        };
        let bind = get("BIND_ADDR")
            .unwrap_or_else(|| "127.0.0.1:8080".into())
            .parse()
            .map_err(|e| ConfigError(format!("BIND_ADDR: {e}")))?;

        Ok(Self {
            gateway,
            midtrans,
            xendit,
            reconcile,
            reconcile_interval,
            #[cfg(feature = "subscription")]
            subscriptions,
            #[cfg(feature = "subscription")]
            subscriptions_interval,
            bind,
        })
    }

    /// Gateway adapters for every configured provider.
    pub fn gateways(&self) -> Result<Gateways, GatewayError> {
        let mut g = Gateways::new();
        if let Some(m) = &self.midtrans {
            g = g.with(MidtransGateway::new(&m.config, &m.api_url, &m.snap_url)?);
        }
        if let Some(x) = &self.xendit {
            g = g.with(XenditGateway::new(&x.config, &x.api_url)?);
        }
        Ok(g)
    }
}

/// Loads `KEY=VALUE` lines from `path` into the environment, without
/// overriding variables that are already set (same rules as `ci.sh`).
/// Returns the keys that were set. A missing file is not an error.
///
/// Call this at start-up, before any other thread exists.
pub fn load_dotenv(path: &std::path::Path) -> std::io::Result<Vec<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut set = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        if std::env::var_os(key).is_none() {
            // SAFETY: documented to run at start-up while single-threaded.
            unsafe { std::env::set_var(key, value) };
            set.push(key.to_owned());
        }
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(vars: &[(&str, &str)]) -> Result<AppConfig, ConfigError> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        AppConfig::from_lookup(|k| map.get(k).cloned())
    }

    const BOTH: [(&str, &str); 3] = [
        ("MIDTRANS_SERVER_KEY", "SB-Mid-server-x"),
        ("XENDIT_SECRET_KEY", "xnd_development_x"),
        ("XENDIT_CALLBACK_TOKEN", "tok"),
    ];

    #[test]
    fn defaults() {
        let c = cfg(&[]).unwrap();
        assert!(c.gateway.is_none() && c.midtrans.is_none() && c.xendit.is_none());
        assert_eq!(c.reconcile.pending_after, Duration::from_secs(600));
        assert_eq!(c.reconcile_interval, Duration::from_secs(60));
        assert_eq!(c.bind.to_string(), "127.0.0.1:8080");
        assert_eq!(
            cfg(&BOTH).unwrap().midtrans.unwrap().api_url,
            midtrans::SANDBOX_URL
        );
    }

    #[test]
    fn primary_and_fallback() {
        let mut v = BOTH.to_vec();
        v.extend([
            ("GATEWAY_PRIMARY", "xendit"),
            ("GATEWAY_FALLBACK", "midtrans"),
        ]);
        let c = cfg(&v).unwrap();
        assert_eq!(
            c.gateway,
            Some(GatewayConfig {
                primary: "xendit".into(),
                fallback: Some("midtrans".into())
            })
        );
        let providers: Vec<_> = c
            .gateways()
            .unwrap()
            .providers()
            .map(str::to_owned)
            .collect();
        assert_eq!(providers.len(), 2);
    }

    #[test]
    fn rejects_inconsistent_settings() {
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v = BOTH.to_vec();
            v.extend_from_slice(extra);
            cfg(&v)
        };
        assert!(with(&[("GATEWAY_PRIMARY", "stripe")]).is_err());
        assert!(
            with(&[
                ("GATEWAY_PRIMARY", "xendit"),
                ("GATEWAY_FALLBACK", "xendit")
            ])
            .is_err()
        );
        assert!(with(&[("GATEWAY_FALLBACK", "xendit")]).is_err());
        assert!(
            cfg(&[("GATEWAY_PRIMARY", "midtrans")]).is_err(),
            "no Midtrans key"
        );
        assert!(cfg(&[("XENDIT_SECRET_KEY", "x")]).is_err(), "token missing");
        assert!(cfg(&[("RECONCILE_PENDING_AFTER_SECS", "10m")]).is_err());
        assert!(cfg(&[("BIND_ADDR", "nope")]).is_err());
        #[cfg(feature = "subscription")]
        {
            assert!(cfg(&[("SUBSCRIPTION_RETRY_DAYS", "1,3")]).is_err());
            assert!(cfg(&[("SUBSCRIPTION_GRACE_DAYS", "a week")]).is_err());
            let c = cfg(&[
                ("SUBSCRIPTION_RETRY_DAYS", "2, 4, 6"),
                ("SUBSCRIPTION_GRACE_DAYS", "10"),
            ])
            .unwrap();
            assert_eq!(
                (c.subscriptions.retry_days, c.subscriptions.grace_days),
                ([2, 4, 6], 10)
            );
        }
    }
}
