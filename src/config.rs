use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::fmt;
use std::path::Path;

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct SwitchConfig {
    pub name: String,
    pub host: String,
    pub username: String,
    pub password: String,
    #[serde(default = "default_api_port")]
    pub port: u16,
}

impl fmt::Debug for SwitchConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwitchConfig")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("port", &self.port)
            .finish()
    }
}

fn default_api_port() -> u16 {
    8728
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Config {
    pub webhook_url: String,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_sfp_prefix")]
    pub sfp_name_prefix: String,
    #[serde(default = "default_healthy_secs")]
    pub healthy_after_reconnect_secs: u64,
    /// Alert when a running port (any port, not just SFP) negotiates below this rate.
    #[serde(default = "default_min_link_speed_mbps")]
    pub min_link_speed_mbps: u64,
    pub switches: Vec<SwitchConfig>,
}

fn default_poll_interval() -> u64 {
    60
}

fn default_sfp_prefix() -> String {
    "sfp".into()
}

fn default_healthy_secs() -> u64 {
    900
}

fn default_min_link_speed_mbps() -> u64 {
    1000
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read config: {}", path.display()))?;
        let cfg: Config = serde_yaml::from_str(&raw).context("parse config YAML")?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.switches.is_empty() {
            return Err(anyhow!("config: switches list is empty"));
        }
        if !self.webhook_url.starts_with("http://") && !self.webhook_url.starts_with("https://") {
            return Err(anyhow!(
                "config: webhook_url must start with http:// or https://"
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for sw in &self.switches {
            if !seen.insert(&sw.name) {
                return Err(anyhow!("config: duplicate switch name '{}'", sw.name));
            }
        }
        if self.poll_interval_secs == 0 {
            return Err(anyhow!("config: poll_interval_secs must be > 0"));
        }
        if self.healthy_after_reconnect_secs == 0 {
            return Err(anyhow!("config: healthy_after_reconnect_secs must be > 0"));
        }
        if self.min_link_speed_mbps == 0 {
            return Err(anyhow!("config: min_link_speed_mbps must be > 0"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_tmp(yaml: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(yaml.as_bytes()).unwrap();
        f
    }

    #[test]
    fn loads_valid_config() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
switches:
  - name: sw1
    host: 10.0.0.1
    username: admin
    password: pw
"#;
        let f = write_tmp(yaml);
        let cfg = Config::load(f.path()).unwrap();
        assert_eq!(cfg.poll_interval_secs, 60); // default
        assert_eq!(cfg.sfp_name_prefix, "sfp"); // default
        assert_eq!(cfg.switches[0].port, 8728); // default
        assert_eq!(cfg.min_link_speed_mbps, 1000); // default
        assert_eq!(cfg.switches.len(), 1);
    }

    #[test]
    fn debug_redacts_password() {
        let sw = SwitchConfig {
            name: "sw1".into(),
            host: "10.0.0.1".into(),
            username: "admin".into(),
            password: "supersecret".into(),
            port: 8728,
        };
        let s = format!("{:?}", sw);
        assert!(!s.contains("supersecret"), "password leaked: {}", s);
        assert!(s.contains("<redacted>"));
    }

    #[test]
    fn rejects_empty_switches() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
switches: []
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("switches list is empty"));
    }

    #[test]
    fn rejects_duplicate_switch_names() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
  - { name: sw1, host: 10.0.0.2, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("duplicate switch name"));
    }

    #[test]
    fn rejects_non_http_webhook() {
        let yaml = r#"
webhook_url: "ftp://nope/wh"
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("http://"));
    }

    #[test]
    fn rejects_zero_poll_interval() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
poll_interval_secs: 0
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("poll_interval_secs"));
    }

    #[test]
    fn default_healthy_after_reconnect_secs_is_900() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let cfg = Config::load(f.path()).unwrap();
        assert_eq!(cfg.healthy_after_reconnect_secs, 900);
    }

    #[test]
    fn rejects_zero_healthy_after_reconnect_secs() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
healthy_after_reconnect_secs: 0
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("healthy_after_reconnect_secs"));
    }

    #[test]
    fn reads_custom_min_link_speed() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
min_link_speed_mbps: 2500
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let cfg = Config::load(f.path()).unwrap();
        assert_eq!(cfg.min_link_speed_mbps, 2500);
    }

    #[test]
    fn rejects_zero_min_link_speed() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
min_link_speed_mbps: 0
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let f = write_tmp(yaml);
        let err = Config::load(f.path()).unwrap_err();
        assert!(err.to_string().contains("min_link_speed_mbps"));
    }
}
