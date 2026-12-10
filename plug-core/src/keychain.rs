//! Platform Keychain initialization and entry construction.
//!
//! All credential domains (`oauth`, `secrets`, `slack_events`) share one
//! initialization path and one Keychain service name.

use std::sync::OnceLock;

use crate::platform_keyring;

#[cfg(target_os = "linux")]
const LINUX_KEYRING_PREFIX: &str = "keyring-rs:";

#[cfg(target_os = "linux")]
fn linux_keyring_store()
-> platform_keyring::Result<std::sync::Arc<linux_keyutils_keyring_store::Store>> {
    linux_keyutils_keyring_store::Store::new_with_configuration(&std::collections::HashMap::from([
        ("prefix", LINUX_KEYRING_PREFIX),
    ]))
}

#[cfg(target_os = "linux")]
pub(crate) fn initialize() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();

    INIT.get_or_init(|| {
        let store = linux_keyring_store().map_err(|error| error.to_string())?;
        platform_keyring::set_default_store(store);
        Ok(())
    })
    .clone()
}

/// `keyring` installs its platform store on the first `Entry::new`, behind a
/// flag it sets before the store exists. A second thread arriving in that
/// window gets `NoDefaultStore`, which a read treats as a missing Keychain
/// entry. Building the first entry under a `OnceLock` makes everyone else wait
/// for the store. Constructing an entry does not touch the Keychain.
#[cfg(not(target_os = "linux"))]
pub(crate) fn initialize() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();

    INIT.get_or_init(|| {
        platform_keyring::Entry::new(crate::paths::KEYCHAIN_SERVICE, "oauth:store-init")
            .map(drop)
            .map_err(|error| error.to_string())
    })
    .clone()
}

/// Initialize the platform keyring and construct an entry under Plug's
/// Keychain service.
pub(crate) fn entry(account: &str) -> Result<platform_keyring::Entry, String> {
    initialize()?;
    platform_keyring::Entry::new(crate::paths::KEYCHAIN_SERVICE, account)
        .map_err(|error| error.to_string())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{LINUX_KEYRING_PREFIX, linux_keyring_store};

    #[test]
    fn linux_keyring_store_preserves_v3_description_prefix() {
        let store = linux_keyring_store().expect("linux keyutils store");
        assert_eq!(store.delimiters[0], LINUX_KEYRING_PREFIX);
        assert_eq!(store.delimiters[1], "@");
        assert_eq!(store.delimiters[2], "");
    }
}
