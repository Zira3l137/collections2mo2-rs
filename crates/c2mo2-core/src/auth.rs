//! Nexus Mods personal API keys shared by the GUI and CLI.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::header::HeaderValue;

use crate::nexus::{NexusError, NexusResult, APPLICATION_NAME};

const API_KEY_ENV: &str = "NEXUS_API_KEY";
const PERSONAL_KEY_USERNAME: &str = "nexus-personal-api-key";

fn api_key_from_dotenv(text: &str) -> Option<&str> {
    text.lines().rev().find_map(|line| {
        let line = line.trim();
        let (name, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
        (name.trim() == API_KEY_ENV).then(|| value.trim().trim_matches(['"', '\'']))
    })
}

/// An explicit environment setting takes precedence over the local .env.
fn configured_api_key() -> Option<NexusResult<HeaderValue>> {
    static DOTENV_API_KEY: Lazy<Option<String>> = Lazy::new(|| {
        let text = std::fs::read_to_string(".env").ok()?;
        api_key_from_dotenv(&text).map(str::to_owned)
    });
    let key = std::env::var(API_KEY_ENV).ok().or_else(|| DOTENV_API_KEY.clone())?;
    (!key.trim().is_empty()).then(|| parse_personal_api_key(&key))
}

pub fn api_key_override_configured() -> bool {
    configured_api_key().is_some()
}

pub(crate) fn parse_personal_api_key(key: &str) -> NexusResult<HeaderValue> {
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(NexusError::Api("Enter a valid personal API key from Nexus Mods.".into()));
    }
    let mut header = HeaderValue::from_str(key).map_err(|_| NexusError::Api("The personal API key contains invalid characters.".into()))?;
    header.set_sensitive(true);
    Ok(header)
}

fn personal_key_entry() -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(APPLICATION_NAME, PERSONAL_KEY_USERNAME)
}

/// A key entered in the GUI, with an in-memory copy for this session.
struct PersonalKey {
    header: Option<HeaderValue>,
    stored: bool,
}

static CACHED_PERSONAL: Mutex<Option<PersonalKey>> = Mutex::new(None);

fn load_personal_key() -> PersonalKey {
    let saved = personal_key_entry().and_then(|entry| entry.get_password()).ok();
    PersonalKey {
        stored: saved.is_some(),
        header: saved.and_then(|key| parse_personal_api_key(&key).ok()),
    }
}

fn saved_personal_key() -> Option<HeaderValue> {
    CACHED_PERSONAL.lock().get_or_insert_with(load_personal_key).header.clone()
}

/// Remember an already-validated key. It remains usable for this session if the OS
/// credential store is unavailable.
pub(crate) fn remember_personal_key(key: HeaderValue) -> bool {
    let mut cached = CACHED_PERSONAL.lock();
    let stored = key
        .to_str()
        .is_ok_and(|text| personal_key_entry().and_then(|entry| entry.set_password(text)).is_ok());
    let has_stored_key = stored || cached.as_ref().is_some_and(|state| state.stored);
    *cached = Some(PersonalKey {
        header: Some(key),
        stored: has_stored_key,
    });
    stored
}

pub(crate) fn forget_personal_key() -> Result<(), keyring::Error> {
    // Populate the cache if called from a CLI logout before any credential lookup.
    let mut cached = CACHED_PERSONAL.lock();
    let state = cached.get_or_insert_with(load_personal_key);
    state.header = None;
    if state.stored {
        match personal_key_entry().and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => state.stored = false,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Resolves the saved key or an explicit override, including invalid overrides.
pub(crate) fn current_api_key() -> NexusResult<Option<HeaderValue>> {
    match configured_api_key() {
        Some(key) => key.map(Some),
        None => Ok(saved_personal_key()),
    }
}

pub fn default_api_key() -> Option<HeaderValue> {
    current_api_key().ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_personal_key_is_trimmed_and_sensitive() {
        let key = parse_personal_api_key("  test-token\r\n").unwrap();
        assert_eq!(key.to_str().unwrap(), "test-token");
        assert!(key.is_sensitive());
        assert!(parse_personal_api_key("  ").is_err());
        assert!(parse_personal_api_key("test-token\r\nInvalid").is_err());
    }

    #[test]
    fn dotenv_uses_the_last_active_key_assignment() {
        let settings = "# NEXUS_API_KEY=commented\nNEXUS_API_KEY=old\nexport NEXUS_API_KEY = 'test-value'\n";
        assert_eq!(api_key_from_dotenv(settings), Some("test-value"));
        assert_eq!(api_key_from_dotenv("OTHER_NEXUS_API_KEY=no\n# NEXUS_API_KEY=no"), None);
    }
}
