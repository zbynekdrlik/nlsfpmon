use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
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

/// Expected link speeds. A device rule (by MAC) applies when that MAC is the only learned
/// MAC on a port; otherwise a port rule; otherwise `min_link_speed_mbps`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct ExpectedSpeeds {
    /// MAC address (any case, `:` separated) → expectation. Normalised to upper case on load.
    #[serde(default)]
    pub devices: BTreeMap<String, DeviceExpectation>,
    #[serde(default)]
    pub ports: Vec<PortExpectation>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceExpectation {
    pub mbps: u64,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PortExpectation {
    /// Switch `name` from the `switches` list (not the RouterOS identity).
    pub switch: String,
    pub port: String,
    pub mbps: u64,
    #[serde(default)]
    pub name: Option<String>,
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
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
    /// Per-device / per-port expected link speeds overriding `min_link_speed_mbps`.
    #[serde(default)]
    pub expected_speeds: ExpectedSpeeds,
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
        let mut cfg: Config = serde_yaml::from_str(&raw).context("parse config YAML")?;
        let mut devices = BTreeMap::new();
        for (mac, e) in std::mem::take(&mut cfg.expected_speeds.devices) {
            let norm = mac.trim().to_ascii_uppercase();
            if devices.insert(norm.clone(), e).is_some() {
                return Err(anyhow!(
                    "config: expected_speeds.devices: MAC {} listed twice",
                    norm
                ));
            }
        }
        cfg.expected_speeds.devices = devices;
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
        for (mac, e) in &self.expected_speeds.devices {
            if !is_mac(mac) {
                return Err(anyhow!(
                    "config: expected_speeds.devices: '{}' is not a MAC address",
                    mac
                ));
            }
            if e.mbps == 0 {
                return Err(anyhow!(
                    "config: expected_speeds.devices.{}: mbps must be > 0",
                    mac
                ));
            }
        }
        let mut seen_ports = std::collections::HashSet::new();
        for p in &self.expected_speeds.ports {
            if !self.switches.iter().any(|s| s.name == p.switch) {
                return Err(anyhow!(
                    "config: expected_speeds.ports: unknown switch '{}' (use a name from switches)",
                    p.switch
                ));
            }
            if p.mbps == 0 {
                return Err(anyhow!(
                    "config: expected_speeds.ports {}/{}: mbps must be > 0",
                    p.switch,
                    p.port
                ));
            }
            if !seen_ports.insert((&p.switch, &p.port)) {
                return Err(anyhow!(
                    "config: expected_speeds.ports: duplicate {}/{}",
                    p.switch,
                    p.port
                ));
            }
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

    #[test]
    fn expected_speeds_default_empty() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let cfg = Config::load(write_tmp(yaml).path()).unwrap();
        assert!(cfg.expected_speeds.devices.is_empty());
        assert!(cfg.expected_speeds.ports.is_empty());
    }

    #[test]
    fn expected_speeds_parsed_and_mac_normalised() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
expected_speeds:
  devices:
    "74:56:3c:30:69:7e": { mbps: 2500, name: ableton-foh }
  ports:
    - { switch: sw1, port: sfp-sfpplus1, mbps: 10000, name: trunk }
    - { switch: sw1, port: ether1, mbps: 100 }
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let cfg = Config::load(write_tmp(yaml).path()).unwrap();
        let d = &cfg.expected_speeds.devices["74:56:3C:30:69:7E"];
        assert_eq!(d.mbps, 2500);
        assert_eq!(d.name, "ableton-foh");
        assert_eq!(cfg.expected_speeds.ports.len(), 2);
        assert_eq!(cfg.expected_speeds.ports[0].name.as_deref(), Some("trunk"));
        assert_eq!(cfg.expected_speeds.ports[1].name, None);
    }

    fn load_err(yaml: &str) -> String {
        Config::load(write_tmp(yaml).path())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn expected_speeds_rejects_same_mac_in_two_cases() {
        let yaml = r#"
webhook_url: "https://example.com/wh"
expected_speeds:
  devices:
    "aa:bb:cc:dd:ee:ff": { mbps: 100, name: one }
    "AA:BB:CC:DD:EE:FF": { mbps: 2500, name: two }
switches:
  - { name: sw1, host: 10.0.0.1, username: a, password: b }
"#;
        let err = Config::load(write_tmp(yaml).path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("listed twice"), "{}", err);
    }

    #[test]
    fn expected_speeds_rejects_bad_mac_zero_unknown_switch_duplicate() {
        let head = "webhook_url: \"https://example.com/wh\"\nswitches:\n  - { name: sw1, host: 10.0.0.1, username: a, password: b }\n";
        assert!(load_err(&format!(
            "{}expected_speeds:\n  devices:\n    \"zz:00\": {{ mbps: 100, name: x }}\n",
            head
        ))
        .contains("not a MAC"));
        assert!(load_err(&format!(
            "{}expected_speeds:\n  devices:\n    \"00:11:22:33:44:55\": {{ mbps: 0, name: x }}\n",
            head
        ))
        .contains("mbps must be > 0"));
        assert!(load_err(&format!(
            "{}expected_speeds:\n  ports:\n    - {{ switch: nope, port: ether1, mbps: 100 }}\n",
            head
        ))
        .contains("unknown switch"));
        assert!(load_err(&format!(
            "{}expected_speeds:\n  ports:\n    - {{ switch: sw1, port: ether1, mbps: 0 }}\n",
            head
        ))
        .contains("mbps must be > 0"));
        assert!(load_err(&format!("{}expected_speeds:\n  ports:\n    - {{ switch: sw1, port: ether1, mbps: 100 }}\n    - {{ switch: sw1, port: ether1, mbps: 1000 }}\n", head)).contains("duplicate"));
    }
}
