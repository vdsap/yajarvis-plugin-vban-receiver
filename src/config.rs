//! Typed configuration mapped from YaJarvis web panel settings.

use serde_json::{Map, Value};
use std::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeMode {
    Station,
    Vban,
}

impl Default for VolumeMode {
    fn default() -> Self {
        Self::Station
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VbanConfig {
    pub enabled: bool,
    pub listen_port: u16,
    pub stream_name: String,
    pub allowed_ip: Option<IpAddr>,
    pub volume_mode: VolumeMode,
    pub gain_pct: u16,
    pub jitter_ms: u16,
    pub alsa_buffer_ms: u16,
    pub idle_timeout_s: u16,
    pub output_rate: u32,
    pub auto_resample: bool,
    pub mono_to_stereo: bool,
}

impl Default for VbanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen_port: 6980,
            stream_name: "Stream1".to_string(),
            allowed_ip: None,
            volume_mode: VolumeMode::Station,
            gain_pct: 100,
            jitter_ms: 40,
            alsa_buffer_ms: 60,
            idle_timeout_s: 3,
            // Android has only mini1-pcm (48 kHz at most): no 96 kHz dmix there.
            output_rate: if cfg!(target_os = "android") { 48_000 } else { 96_000 },
            auto_resample: true,
            mono_to_stereo: true,
        }
    }
}

impl VbanConfig {
    pub fn from_settings(map: &Map<String, Value>) -> Self {
        let mut cfg = Self::default();

        if let Some(v) = map.get("enabled").and_then(as_bool) {
            cfg.enabled = v;
        }
        if let Some(v) = map.get("listen_port").and_then(as_u64) {
            cfg.listen_port = v.clamp(1024, 65535) as u16;
        }
        if let Some(s) = map.get("stream_name").and_then(Value::as_str) {
            let trimmed: String = s.trim().chars().take(16).collect();
            cfg.stream_name = trimmed;
        }
        if let Some(s) = map.get("allowed_ip").and_then(Value::as_str) {
            let trimmed = s.trim();
            cfg.allowed_ip = if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<IpAddr>().ok()
            };
        }
        if let Some(s) = map.get("volume_mode").and_then(Value::as_str) {
            cfg.volume_mode = match s.trim().to_ascii_lowercase().as_str() {
                "vban" => VolumeMode::Vban,
                _ => VolumeMode::Station,
            };
        }
        if let Some(v) = map.get("gain").and_then(as_u64) {
            cfg.gain_pct = v.clamp(0, 150) as u16;
        }
        if let Some(v) = map.get("jitter_ms").and_then(as_u64) {
            cfg.jitter_ms = v.clamp(10, 200) as u16;
        }
        if let Some(v) = map.get("alsa_buffer_ms").and_then(as_u64) {
            cfg.alsa_buffer_ms = v.clamp(20, 300) as u16;
        }
        if let Some(v) = map.get("idle_timeout_s").and_then(as_u64) {
            cfg.idle_timeout_s = v.clamp(1, 30) as u16;
        }
        if let Some(v) = map.get("output_rate").and_then(as_u64) {
            cfg.output_rate = if v == 48_000 || cfg!(target_os = "android") { 48_000 } else { 96_000 };
        }
        if let Some(v) = map.get("auto_resample").and_then(as_bool) {
            cfg.auto_resample = v;
        }
        if let Some(v) = map.get("mono_to_stereo").and_then(as_bool) {
            cfg.mono_to_stereo = v;
        }

        cfg
    }

    pub fn effective_gain_pct(&self) -> u16 {
        match self.volume_mode {
            VolumeMode::Station => 100,
            VolumeMode::Vban => self.gain_pct,
        }
    }

    pub fn needs_socket_rebind(&self, other: &Self) -> bool {
        self.enabled != other.enabled || self.listen_port != other.listen_port
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_u64().map(|x| x != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.round() as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_clamps_settings() {
        let val = json!({
            "enabled": false,
            "listen_port": 70000,
            "stream_name": "  ThisStreamNameIsWayTooLong  ",
            "allowed_ip": "192.168.2.50",
            "gain": 250,
            "jitter_ms": 5,
            "alsa_buffer_ms": 500,
            "idle_timeout_s": 0,
            "auto_resample": false,
            "mono_to_stereo": true
        });
        let cfg = VbanConfig::from_settings(val.as_object().unwrap());
        assert!(!cfg.enabled);
        assert_eq!(cfg.listen_port, 65535);
        assert_eq!(cfg.stream_name.len(), 16);
        assert_eq!(cfg.allowed_ip, Some("192.168.2.50".parse().unwrap()));
        assert_eq!(cfg.gain_pct, 150);
        assert_eq!(cfg.volume_mode, VolumeMode::Station);
        assert_eq!(cfg.effective_gain_pct(), 100);
        assert_eq!(cfg.jitter_ms, 10);
        assert_eq!(cfg.alsa_buffer_ms, 300);
        assert_eq!(cfg.idle_timeout_s, 1);
        assert!(!cfg.auto_resample);
        assert!(cfg.mono_to_stereo);
    }

    #[test]
    fn volume_mode_vban_uses_configured_gain() {
        let val = json!({
            "volume_mode": "vban",
            "gain": 65
        });
        let cfg = VbanConfig::from_settings(val.as_object().unwrap());
        assert_eq!(cfg.volume_mode, VolumeMode::Vban);
        assert_eq!(cfg.effective_gain_pct(), 65);
    }
}
