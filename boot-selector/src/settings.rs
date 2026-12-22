//! What the selector has to know, in a file that a person writes: see selector.example.toml.
use std::collections::BTreeMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::Result;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Addresses of the broker, in order of preference.
    pub brokers: Vec<Ipv4Addr>,
    #[serde(default = "mqtt_port")]
    pub port: u16,
    /// What the topics start with: `<topic>/target` and `<topic>/status`.
    pub topic: String,
    /// The system to start when nothing was asked, or nobody could be asked.
    pub fallback: String,
    /// Longest search for the wish, network included.
    #[serde(default = "half_a_minute")]
    pub patience_seconds: u64,
    /// Name of each system in the messages, and that of its entry in the firmware's list.
    pub systems: BTreeMap<String, String>,
    /// Hardware addresses of brokers that cannot be discovered from here.
    #[serde(default)]
    pub neighbours: BTreeMap<Ipv4Addr, HardwareAddress>,
    /// Two letters, for the Wi-Fi channels that are allowed there.
    #[serde(default)]
    pub wifi_country: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct HardwareAddress(pub [u8; 6]);

impl TryFrom<String> for HardwareAddress {
    type Error = String;

    fn try_from(text: String) -> Result<Self> {
        let bytes: Vec<u8> = text.split(':').filter_map(|pair| u8::from_str_radix(pair, 16).ok()).collect();
        let whole = text.split(':').count() == 6;
        bytes.try_into().ok().filter(|_| whole).map(Self).ok_or_else(|| format!("{text:?} is not a hardware address"))
    }
}

fn mqtt_port() -> u16 {
    1883
}

fn half_a_minute() -> u64 {
    30
}

impl Settings {
    pub fn read(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|why| format!("{}: {why}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let settings: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if settings.brokers.is_empty() {
            return Err("no broker".into());
        }
        if !settings.systems.contains_key(&settings.fallback) {
            return Err(format!("the fallback {:?} is not among the systems", settings.fallback));
        }
        Ok(settings)
    }

    pub fn patience(&self) -> Duration {
        Duration::from_secs(self.patience_seconds.clamp(5, 60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_is_right() {
        let settings = Settings::parse(include_str!("../selector.example.toml")).unwrap();
        assert_eq!(settings.port, 1883);
        assert_eq!(settings.systems[&settings.fallback], "agent");
    }

    #[test]
    fn mistakes_are_said() {
        let wrong = |change: &str, to: &str| {
            Settings::parse(&include_str!("../selector.example.toml").replace(change, to)).unwrap_err()
        };
        assert!(wrong("fallback = \"agent\"", "fallback = \"beos\"").contains("beos"));
        assert!(wrong("topic =", "topics =").contains("topics"));
        assert!(wrong("brokers = [", "brokers = [\"nowhere\", ").contains("brokers"));
        let neighbour = "[neighbours]\n\"192.168.1.101\" = \"aa:bb:cc\"";
        assert!(wrong("[systems]", &format!("{neighbour}\n[systems]")).contains("aa:bb:cc"));
    }
}
