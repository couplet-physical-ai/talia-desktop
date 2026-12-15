use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::secrets::Secrets;

/// Credential-store names for service tokens (`secrets::SERVICE` is the service).
const API_TOKEN: &str = "transcription-api-token";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HotkeyMode {
    /// Press once to start, press again to stop.
    Toggle,
    /// Record only while the key is held down.
    Hold,
}

/// How TALIA reaches a TALIA Band (`talia-band/0.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BandTransport {
    Off,
    /// The Band emulator on a loopback TCP port, for development and tests.
    Tcp,
    /// Bluetooth LE; needs a build with the `ble` feature.
    Ble,
}

pub const BAND_ADDRESS: &str = "127.0.0.1:47800";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Accelerator string understood by the global-shortcut plugin, e.g. "F9" or "Alt+Shift+R".
    pub hotkey: String,
    pub mode: HotkeyMode,
    /// Base URL of the self-hosted transcription service.
    pub endpoint: String,
    /// Bearer token for `endpoint`; stored in the OS credential store where available.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_token: String,
    pub auto_transcribe: bool,
    /// Hint for the diarizer (1-4). None lets the service decide.
    pub num_speakers: Option<u8>,
    /// Where WAVs and transcripts are written. None uses the platform default.
    pub recordings_dir: Option<PathBuf>,
    /// Input device name to record from. None means the system default.
    pub input_device: Option<String>,
    /// Chime when recording starts and stops.
    pub sounds: bool,
    pub band_transport: BandTransport,
    /// `host:port` of the Band emulator for `BandTransport::Tcp`. Loopback only.
    pub band_address: String,
    /// The one TALIA Band TALIA works with. None until the user pairs one in Settings.
    pub band_pairing: Option<BandPairing>,
    /// Where the tokens are kept. Not saved: worked out on each load and save.
    #[serde(skip)]
    pub token_store: TokenStore,
}

/// A paired TALIA Band (`talia-band/0.1` hello `device_id`, plus the Bluetooth peripheral).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandPairing {
    pub device_id: String,
    /// The OS's id for the Bluetooth peripheral, when it was paired over Bluetooth.
    #[serde(default)]
    pub peripheral_id: Option<String>,
    /// RFC 3339, local time.
    pub paired_at: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenStore {
    /// The macOS Keychain, Windows Credential Manager or Linux Secret Service.
    #[default]
    Keychain,
    /// No credential store was available, so tokens are in config.json (0600 on unix).
    File,
}

/// Token changes from Settings, which never sees the saved tokens: `None` keeps a saved token,
/// `Some("")` removes it, anything else replaces it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TokenEdits {
    pub api_token: Option<String>,
}

/// What `get_config` gives the window: settings without tokens, plus masked hints.
#[derive(Debug, Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    pub config: Config,
    pub api_token_hint: Option<String>,
    pub token_store: TokenStore,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "F9".into(),
            mode: HotkeyMode::Toggle,
            endpoint: "http://127.0.0.1:8787".into(),
            api_token: String::new(),
            auto_transcribe: true,
            num_speakers: None,
            recordings_dir: None,
            input_device: None,
            sounds: true,
            band_transport: BandTransport::Off,
            band_address: BAND_ADDRESS.into(),
            band_pairing: None,
            token_store: TokenStore::Keychain,
        }
    }
}

impl Config {
    /// Reads config.json and the tokens. Tokens found in an older config file are moved to the
    /// credential store where available and removed from the file; without a store, the file is 0600.
    pub fn load(path: &Path, secrets: &dyn Secrets) -> Self {
        let mut cfg: Self = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                log::warn!("ignoring unreadable config {}: {err}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        let (mut migrated, mut in_file) = (false, false);
        {
            let (name, value) = (API_TOKEN, &mut cfg.api_token);
            if value.trim().is_empty() {
                value.clear();
                match secrets.get(name) {
                    Ok(stored) => *value = stored.unwrap_or_default(),
                    Err(err) => {
                        log::debug!("no OS credential store for {name}: {err:#}");
                        in_file = true;
                    }
                }
            } else {
                match secrets.set(name, value) {
                    Ok(()) => migrated = true,
                    Err(_) => in_file = true,
                }
            }
        }
        cfg.token_store = if in_file { TokenStore::File } else { TokenStore::Keychain };
        if migrated || (in_file && path.exists()) {
            if let Err(err) = cfg.save(path, secrets) {
                log::warn!("could not rewrite {}: {err:#}", path.display());
            } else if migrated {
                log::info!("moved service tokens from {} into the OS credential store", path.display());
            }
        }
        cfg
    }

    /// Writes config.json atomically and stores tokens in the OS credential store where available.
    pub fn save(&mut self, path: &Path, secrets: &dyn Secrets) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            files::create_private_dir(dir)?;
        }
        let mut on_disk = self.clone();
        let mut in_file = false;
        {
            let (name, disk) = (API_TOKEN, &mut on_disk.api_token);
            let value = disk.trim().to_string();
            let stored = if value.is_empty() { secrets.delete(name) } else { secrets.set(name, &value) };
            match stored {
                Ok(()) => disk.clear(),
                Err(_) if value.is_empty() => {}
                Err(err) => {
                    log::warn!("no OS credential store ({err:#}); keeping {name} in {} (readable only by you)", path.display());
                    in_file = true;
                }
            }
        }
        files::replace_private(path, &serde_json::to_vec_pretty(&on_disk)?)?;
        self.token_store = if in_file { TokenStore::File } else { TokenStore::Keychain };
        Ok(())
    }

    /// The settings for the window: tokens replaced by masked hints.
    pub fn for_window(&self) -> SettingsView {
        let mut config = self.clone();
        config.api_token.clear();
        SettingsView {
            config,
            api_token_hint: mask(&self.api_token),
            token_store: self.token_store,
        }
    }

    /// Applies settings from the window to `self`; a token is bound to its service URL, so changing
    /// an address requires entering the token again.
    pub fn with_settings(&self, mut new: Config, edits: TokenEdits) -> anyhow::Result<Config> {
        if !new.endpoint.trim().is_empty() {
            check_service_url("Server", &new.endpoint)?;
        }
        new.api_token = token_after(&self.api_token, edits.api_token, &self.endpoint, &new.endpoint, "token")?;
        new.band_pairing = self.band_pairing.clone();
        new.token_store = self.token_store;
        Ok(new)
    }

    /// Whether `device_id` is the paired TALIA Band.
    pub fn band_is_paired(&self, device_id: &str) -> bool {
        self.band_pairing.as_ref().is_some_and(|p| !p.device_id.is_empty() && p.device_id == device_id)
    }

    /// The Band emulator address; `TALIA_BAND_ADDR` overrides it for tests.
    pub fn band_address(&self) -> String {
        std::env::var("TALIA_BAND_ADDR").unwrap_or_else(|_| self.band_address.trim().to_string())
    }

    pub fn transcription_enabled(&self) -> bool {
        !self.endpoint.trim().is_empty()
    }
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

fn token_after(saved: &str, edit: Option<String>, old_url: &str, new_url: &str, what: &str) -> anyhow::Result<String> {
    match edit {
        Some(token) => Ok(token.trim().to_string()),
        None if saved.is_empty() || same_url(old_url, new_url) => Ok(saved.to_string()),
        None => bail!("Enter the {what} again to use it with {}.", new_url.trim()),
    }
}

/// Service addresses must use https. Plain http is allowed only to this computer.
pub fn check_service_url(what: &str, url: &str) -> anyhow::Result<()> {
    let url = url.trim();
    let parsed = reqwest::Url::parse(url).map_err(|_| anyhow!("{what} \"{url}\" is not a web address"))?;
    let host = parsed.host_str().unwrap_or_default();
    match parsed.scheme() {
        "https" if !host.is_empty() => Ok(()),
        "http" if matches!(host, "localhost" | "127.0.0.1" | "[::1]") => Ok(()),
        "http" => bail!("{what} must start with https:// (plain http is only allowed to localhost)"),
        _ => bail!("{what} must start with https://"),
    }
}

/// A short masked token hint. None when there is no token.
pub fn mask(token: &str) -> Option<String> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let prefix = token.split_once('_').map_or("", |(p, _)| p);
    let prefix = if !prefix.is_empty() && prefix.len() <= 6 { format!("{prefix}_") } else { String::new() };
    let chars: Vec<char> = token.chars().collect();
    let tail: String = if chars.len() >= 16 { chars[chars.len() - 4..].iter().collect() } else { String::new() };
    Some(format!("{prefix}••••{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::testing::{Memory, Unavailable};

    #[test]
    fn defaults_to_the_local_transcription_service() {
        let cfg = Config::default();
        assert_eq!(cfg.endpoint, "http://127.0.0.1:8787");
        assert!(cfg.transcription_enabled());
        assert_eq!(cfg.band_transport, BandTransport::Off);
    }

    #[test]
    fn round_trips_through_disk_and_ignores_removed_backend_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"removed_setting":"ignored","hotkey":"F8","endpoint":"http://127.0.0.1:8788"}"#).unwrap();
        let mut cfg = Config::load(&path, &Memory::default());
        assert_eq!(cfg.hotkey, "F8");
        assert_eq!(cfg.endpoint, "http://127.0.0.1:8788");
        cfg.mode = HotkeyMode::Hold;
        cfg.band_pairing = Some(BandPairing { device_id: "band-3f9a1c".into(), peripheral_id: None, paired_at: "t".into() });
        cfg.save(&path, &Memory::default()).unwrap();
        let loaded = Config::load(&path, &Memory::default());
        assert_eq!(loaded.mode, HotkeyMode::Hold);
        assert_eq!(loaded.band_pairing.as_ref().unwrap().device_id, "band-3f9a1c");
    }

    #[test]
    fn tokens_move_to_the_credential_store_and_leave_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"api_token":"service-secret","hotkey":"F8"}"#).unwrap();
        let keychain = Memory::default();
        let cfg = Config::load(&path, &keychain);
        assert_eq!(cfg.api_token, "service-secret");
        assert_eq!(keychain.value(API_TOKEN).as_deref(), Some("service-secret"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("service-secret") && !text.contains("_token"));
    }

    #[test]
    fn tokens_stay_private_in_a_file_when_no_credential_store_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"api_token":"private-token"}"#).unwrap();
        let cfg = Config::load(&path, &Unavailable);
        assert_eq!(cfg.api_token, "private-token");
        assert_eq!(cfg.token_store, TokenStore::File);
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn the_window_never_sees_saved_tokens() {
        let cfg = Config { api_token: "service-token-value".into(), ..Config::default() };
        let json = serde_json::to_string(&cfg.for_window()).unwrap();
        assert!(!json.contains("service-token-value"), "{json}");
        assert!(json.contains(r#""api_token_hint":"••••alue""#), "{json}");
        assert_eq!(mask(""), None);
    }

    #[test]
    fn changing_a_service_url_requires_a_new_token() {
        let saved = Config { api_token: "secret-token".into(), ..Config::default() };
        let changed = Config { endpoint: "https://transcribe.example.org".into(), ..saved.for_window().config };
        assert!(saved.with_settings(changed.clone(), TokenEdits::default()).unwrap_err().to_string().contains("Enter the token again"));
        let changed = saved.with_settings(changed, TokenEdits { api_token: Some("new-token".into()) }).unwrap();
        assert_eq!(changed.api_token, "new-token");
    }

    #[test]
    fn service_urls_are_https_except_loopback() {
        for ok in ["https://transcribe.example.org", "https://192.0.2.8:8787/", "http://127.0.0.1:8797", "http://localhost:8787", "http://[::1]:8787"] {
            assert!(check_service_url("x", ok).is_ok(), "{ok}");
        }
        for bad in ["http://gpu.example:8787", "http://localhost.evil.example", "http://127.0.0.1@evil.example", "ftp://127.0.0.1", "https://"] {
            assert!(check_service_url("x", bad).is_err(), "{bad}");
        }
    }
}
