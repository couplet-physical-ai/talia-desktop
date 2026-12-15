//! Service tokens live in the OS credential store: the macOS Keychain, the Windows Credential
//! Manager, or the Secret Service on Linux (GNOME Keyring, KWallet). `config` moves them there and
//! falls back to its own 0600 file only when no store is available (headless Linux, CI).

/// Keychain service name for TALIA's items; stable across releases for credential lookup.
pub const SERVICE: &str = "io.github.couplet-physical-ai.talia";

/// The service actually used: `SERVICE`, or `TALIA_KEYCHAIN_SERVICE` for the macOS smoke tests, so
/// their throwaway tokens never land on (or overwrite) the real items.
fn service() -> String {
    std::env::var("TALIA_KEYCHAIN_SERVICE").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| SERVICE.to_string())
}

/// Where `config` keeps secrets. The OS store in the app; an in-memory one in tests.
pub trait Secrets: Send + Sync {
    /// `Ok(None)` when nothing is stored under `name`; `Err` when the store can't be used.
    fn get(&self, name: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, name: &str, value: &str) -> anyhow::Result<()>;
    /// Removing something that isn't there succeeds.
    fn delete(&self, name: &str) -> anyhow::Result<()>;
}

/// The OS credential store, via the `keyring` crate.
pub struct Keyring;

impl Keyring {
    fn entry(name: &str) -> keyring::Result<keyring::Entry> {
        keyring::Entry::new(&service(), name)
    }
}

impl Secrets for Keyring {
    fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
        match Self::entry(name)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        Ok(Self::entry(name)?.set_password(value)?)
    }

    fn delete(&self, name: &str) -> anyhow::Result<()> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

#[cfg(test)]
pub mod testing {
    use super::Secrets;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A working credential store.
    #[derive(Default)]
    pub struct Memory(pub Mutex<HashMap<String, String>>);

    impl Memory {
        pub fn value(&self, name: &str) -> Option<String> {
            self.0.lock().unwrap().get(name).cloned()
        }
    }

    impl Secrets for Memory {
        fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
            Ok(self.value(name))
        }
        fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(name.into(), value.into());
            Ok(())
        }
        fn delete(&self, name: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    /// No credential store at all, like a headless Linux session without a Secret Service.
    pub struct Unavailable;

    impl Secrets for Unavailable {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("no secret service")
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no secret service")
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no secret service")
        }
    }
}
