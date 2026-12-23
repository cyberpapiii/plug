//! The Keychain, as every credential of Plug's own uses it: `oauth`, `secrets`
//! and `slack_events` each keep their accounts under one service name.
//!
//! A build made for tests has [`memory`] in its place, so no test can read or
//! write the Keychain of the person running it. Calls may block.

use crate::types::SecretString;

#[cfg(any(test, feature = "test-helpers"))]
use memory as store;
#[cfg(not(any(test, feature = "test-helpers")))]
use os as store;

/// The value stored under `account`, or `None` when there is none.
pub(crate) fn get(account: &str) -> Result<Option<SecretString>, String> {
    store::get(account)
}

pub(crate) fn set(account: &str, value: &str) -> Result<(), String> {
    store::set(account, value)
}

/// Remove what `account` holds, if anything.
pub(crate) fn remove(account: &str) -> Result<(), String> {
    store::remove(account)
}

#[cfg_attr(any(test, feature = "test-helpers"), allow(dead_code))]
mod os {
    use std::sync::OnceLock;

    use super::SecretString;
    use crate::platform_keyring::{self, Entry, Error};

    pub(super) fn get(account: &str) -> Result<Option<SecretString>, String> {
        match entry(account)?.get_password() {
            Ok(value) => Ok(Some(value.into())),
            Err(Error::NoEntry) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(super) fn set(account: &str, value: &str) -> Result<(), String> {
        entry(account)?
            .set_password(value)
            .map_err(|error| error.to_string())
    }

    pub(super) fn remove(account: &str) -> Result<(), String> {
        match entry(account)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Constructing an entry does not touch the Keychain.
    pub(super) fn entry(account: &str) -> Result<Entry, String> {
        static INIT: OnceLock<Result<(), String>> = OnceLock::new();
        INIT.get_or_init(|| initialize().map_err(|error| error.to_string()))
            .clone()?;
        Entry::new(crate::paths::KEYCHAIN_SERVICE, account).map_err(|error| error.to_string())
    }

    /// `keyring` installs its platform store on the first `Entry::new`, behind a
    /// flag it sets before the store exists. A second thread arriving in that
    /// window gets `NoDefaultStore`, which a read treats as a missing Keychain
    /// entry. Building the first entry under [`entry`]'s `OnceLock` makes
    /// everyone else wait for the store.
    #[cfg(not(target_os = "linux"))]
    fn initialize() -> platform_keyring::Result<()> {
        Entry::new(crate::paths::KEYCHAIN_SERVICE, "oauth:store-init").map(drop)
    }

    #[cfg(target_os = "linux")]
    fn initialize() -> platform_keyring::Result<()> {
        platform_keyring::set_default_store(linux_keyring_store()?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) const LINUX_KEYRING_PREFIX: &str = "keyring-rs:";

    #[cfg(target_os = "linux")]
    pub(super) fn linux_keyring_store()
    -> platform_keyring::Result<std::sync::Arc<linux_keyutils_keyring_store::Store>> {
        linux_keyutils_keyring_store::Store::new_with_configuration(
            &std::collections::HashMap::from([("prefix", LINUX_KEYRING_PREFIX)]),
        )
    }
}

/// The stand-in for the Keychain in a build made for tests: one map for the
/// process, as the Keychain is one for the login.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) mod memory {
    use std::collections::{HashMap, HashSet};
    use std::sync::{LazyLock, Mutex, MutexGuard};

    use super::SecretString;

    #[derive(Default)]
    struct Memory {
        items: HashMap<String, SecretString>,
        reads: HashMap<String, usize>,
        locked: HashSet<String>,
    }

    fn memory() -> MutexGuard<'static, Memory> {
        static MEMORY: LazyLock<Mutex<Memory>> = LazyLock::new(Mutex::default);
        MEMORY.lock().expect("test Keychain mutex poisoned")
    }

    /// The items, unless a test made the Keychain refuse `account`.
    fn unlocked(account: &str) -> Result<MutexGuard<'static, Memory>, String> {
        let memory = memory();
        if memory.locked.contains(account) {
            return Err("the test Keychain refuses this account".to_string());
        }
        Ok(memory)
    }

    pub(super) fn get(account: &str) -> Result<Option<SecretString>, String> {
        let mut memory = unlocked(account)?;
        *memory.reads.entry(account.to_string()).or_default() += 1;
        Ok(memory.items.get(account).cloned())
    }

    pub(super) fn set(account: &str, value: &str) -> Result<(), String> {
        unlocked(account)?
            .items
            .insert(account.to_string(), value.to_string().into());
        Ok(())
    }

    pub(super) fn remove(account: &str) -> Result<(), String> {
        unlocked(account)?.items.remove(account);
        Ok(())
    }

    /// How often `account` has been read.
    #[cfg(test)]
    pub(crate) fn reads(account: &str) -> usize {
        memory().reads.get(account).copied().unwrap_or_default()
    }

    /// Make every call for `account` fail, or stop doing so.
    #[cfg(test)]
    pub(crate) fn lock(account: &str, locked: bool) {
        if locked {
            memory().locked.insert(account.to_string());
        } else {
            memory().locked.remove(account);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    /// Two servers starting together used to race the keyring crate's lazy
    /// store setup: the loser got `NoDefaultStore`, read as an empty Keychain.
    /// Run alone, so this process has not touched the keyring yet.
    #[test]
    fn concurrent_first_keyring_entries_all_see_the_store() {
        const THREADS: usize = 16;
        let barrier = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|index| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    super::os::entry(&format!("oauth:keyring-race-{index}")).is_ok()
                })
            })
            .collect();
        for handle in handles {
            assert!(handle.join().expect("keyring thread panicked"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_keyring_store_preserves_v3_description_prefix() {
        use super::os::{LINUX_KEYRING_PREFIX, linux_keyring_store};

        let store = linux_keyring_store().expect("linux keyutils store");
        assert_eq!(store.delimiters[0], LINUX_KEYRING_PREFIX);
        assert_eq!(store.delimiters[1], "@");
        assert_eq!(store.delimiters[2], "");
    }
}
