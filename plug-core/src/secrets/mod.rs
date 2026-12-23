//! Secret stores.
//!
//! A server's credential in `config.toml` may be a reference, `<store>:<name>`,
//! instead of the value. Only the service follows a reference, and only for the
//! server it is about to start, so a store that cannot answer holds up that one
//! server and nothing else.
//!
//! A store is anything that turns a name into a value. Three are built in:
//! the Keychain, which is the default and does not lock while the person is
//! logged in; the `.env` file; and 1Password, as `op://vault/item/field`. Any
//! other is a command the person names in `[secrets.stores]`.

pub mod command;
pub mod file;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::platform_keyring;

use crate::config::ServerConfig;
use crate::types::SecretString;

pub use crate::config::{CommandStoreConfig, FILE, KEYCHAIN, OP, SecretsConfig};

/// The stores Plug can put a value in. A command store only reads: its own
/// tool is where a value is put.
pub const WRITABLE: [&str; 2] = [KEYCHAIN, FILE];

/// How long one read may take unless the store says otherwise. A store that
/// asks a person for approval can wait forever; a server start cannot.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// What to do about a missing secret, for the stores Plug can write.
fn set_hint(store: &str, name: &str) -> String {
    match store {
        KEYCHAIN => format!("; run `plug secret set {name}`"),
        store if WRITABLE.contains(&store) => {
            format!("; run `plug secret set --store {store} {name}`")
        }
        _ => String::new(),
    }
}

/// Why a reference did not become a value. The messages name the store and
/// the secret, never a value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("no secret named `{name}` in {store}{}", set_hint(.store, .name))]
    Missing { store: String, name: String },
    #[error("waiting for {store}: it did not answer in time")]
    TimedOut { store: String },
    #[error("waiting for {store}: {reason}")]
    Unavailable { store: String, reason: String },
    #[error(
        "`{0}` is not a usable secret name; use letters, digits, `_`, `-`, and `.`, at most 64"
    )]
    InvalidName(String),
}

/// Something that keeps secrets by name. Calls may block.
pub trait SecretStore: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError>;
    /// [`SecretStore::get`], finding any program the store runs on `path`.
    fn get_on(
        &self,
        name: &str,
        path: Option<&OsStr>,
    ) -> Result<Option<SecretString>, SecretError> {
        let _ = path;
        self.get(name)
    }
    fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError>;
    fn remove(&self, name: &str) -> Result<(), SecretError>;

    /// How long a read may take.
    fn timeout(&self) -> Duration {
        READ_TIMEOUT
    }

    /// Whether `name` is one this store can be asked for.
    fn accepts(&self, name: &str) -> bool {
        valid_name(name)
    }
}

/// The values of `server` that may be a reference.
pub(crate) fn reference_values(server: &ServerConfig) -> impl Iterator<Item = &str> {
    server
        .auth_token
        .iter()
        .map(|token| token.as_str())
        .chain(server.env.values().map(String::as_str))
}

/// Whether a value of `server` names `store` as its store, whether or not
/// that store exists.
pub fn names_store(server: &ServerConfig, store: &str) -> bool {
    reference_values(server).any(|value| value.split_once(':').is_some_and(|(id, _)| id == store))
}

/// A secret name is safe to print, to pass to a command, and to use as a
/// Keychain account.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// The reference a config value holds for `name` in `store`.
pub fn reference(store: &str, name: &str) -> String {
    format!("{store}:{name}")
}

/// Whether an environment variable of this name usually holds a credential.
/// A miss leaves the value in the config file, where it was going anyway.
pub fn looks_secret(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    // A name that ends like this says where a credential is, or whose it is.
    let points_elsewhere = [
        "_ID", "_URL", "_URI", "_PATH", "_FILE", "_DIR", "_NAME", "_ACCOUNT", "_USER",
    ]
    .iter()
    .any(|suffix| key.ends_with(suffix));
    if points_elsewhere {
        return false;
    }
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|word| key.contains(word))
        || key == "KEY"
        || key.ends_with("_KEY")
        || key.ends_with("_PAT")
}

/// The name Plug gives a secret it stores on a server's behalf: the server,
/// a dot, and the field. Removing the server takes these with it.
///
/// A name that would lose something, a character Plug has to replace or a
/// tail that does not fit, ends in a digest of the whole server and field,
/// so two servers or two fields never share one.
pub fn name_for(server: &str, field: &str) -> String {
    let plain = format!("{server}.{field}");
    let fits = |text: &str| {
        text.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    };
    if fits(server) && fits(field) && plain.len() <= MAX_NAME {
        return plain;
    }
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(format!("{server}\0{field}")));
    let mut name = readable_name(server, field);
    name.truncate(MAX_NAME - NAME_DIGEST - 1);
    format!("{name}.{}", &digest[..NAME_DIGEST])
}

const MAX_NAME: usize = 64;
const NAME_DIGEST: usize = 12;

/// The server and field with what a name cannot hold replaced, cut to fit.
/// Names were once only this, so a stored secret may still go by it.
fn readable_name(server: &str, field: &str) -> String {
    let safe = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    let mut name = format!("{}.{}", safe(server), safe(field));
    name.truncate(MAX_NAME);
    name
}

/// Whether `name` is one Plug made for `field` of `server`, now or under
/// the older naming.
fn made_for(server: &str, field: &str, name: &str) -> bool {
    // An `env` entry stored under a marked name once went by its own.
    let field_then = field.strip_prefix(ENV_MARK).unwrap_or(field);
    name == name_for(server, field) || name == readable_name(server, field_then)
}

/// Whether `name` holds `field` of `server` or of the server it is a second
/// account of: a copy is named `<server>-<account>` and refers to the
/// secrets made for `<server>`.
fn stored_for(server: &str, field: &str, name: &str) -> bool {
    made_for(server, field, name)
        || server
            .rsplit_once('-')
            .is_some_and(|(base, _)| made_for(base, field, name))
}

/// The field an `env` entry is stored under. Its own name, except that an
/// entry called `token` would take the bearer token's name, so it is marked
/// as an `env` entry. An entry whose name already starts with the mark is
/// marked again, so no two entries can come out the same.
fn env_field(key: &str) -> Cow<'_, str> {
    if key == "token" || key.starts_with(ENV_MARK) {
        Cow::Owned(format!("{ENV_MARK}{key}"))
    } else {
        Cow::Borrowed(key)
    }
}

const ENV_MARK: &str = "env.";

/// A value a person typed, as opposed to a `$VAR`, a redaction placeholder,
/// or nothing.
fn is_literal(value: &str) -> bool {
    !value.is_empty()
        && value != crate::config::REDACTED_SECRET
        && crate::config::env::env_refs(value).is_empty()
}

/// The OS credential store, under the same service name as Plug's OAuth
/// tokens.
pub struct Keychain;

impl Keychain {
    fn entry(name: &str) -> Result<platform_keyring::Entry, SecretError> {
        crate::keychain::entry(&format!("secret:{name}")).map_err(|reason| {
            SecretError::Unavailable {
                store: KEYCHAIN.to_string(),
                reason,
            }
        })
    }

    fn unavailable(error: platform_keyring::Error) -> SecretError {
        SecretError::Unavailable {
            store: KEYCHAIN.to_string(),
            reason: error.to_string(),
        }
    }
}

impl SecretStore for Keychain {
    fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError> {
        match Self::entry(name)?.get_password() {
            Ok(value) => Ok(Some(value.into())),
            Err(platform_keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(Self::unavailable(error)),
        }
    }

    fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError> {
        Self::entry(name)?
            .set_password(value.as_str())
            .map_err(Self::unavailable)
    }

    fn remove(&self, name: &str) -> Result<(), SecretError> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) | Err(platform_keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(Self::unavailable(error)),
        }
    }
}

/// What a store was made from. A store made again from the same thing, as a
/// reload does, keeps the values the old one gave.
#[derive(Clone, PartialEq)]
enum MadeFrom {
    Builtin,
    Config(CommandStoreConfig),
    /// Handed in by [`Stores::with`]; never the same as another.
    Given,
}

#[derive(Clone)]
struct Entry {
    id: String,
    store: Arc<dyn SecretStore>,
    made_from: MadeFrom,
    /// The last value each name gave, so a store that locks after the
    /// service started does not take down a server that restarts. Memory
    /// only.
    last: Arc<Mutex<HashMap<String, SecretString>>>,
}

impl Entry {
    fn last(&self, name: &str) -> Option<SecretString> {
        self.last.lock().ok()?.get(name).cloned()
    }

    fn remember(&self, name: &str, value: Option<&SecretString>) {
        if let Ok(mut last) = self.last.lock() {
            match value {
                Some(value) => last.insert(name.to_string(), value.clone()),
                None => last.remove(name),
            };
        }
    }
}

/// The stores a reference may name.
#[derive(Clone, Default)]
pub struct Stores {
    stores: Vec<Entry>,
}

impl Stores {
    /// The stores every Plug has.
    ///
    /// Where the isolated test credential backend is installed, the Keychain
    /// is a map in memory, so no test reads or writes the Keychain of the
    /// person running it. A test build's config folder is already temporary.
    pub fn builtin() -> Self {
        let file = file::File::new(crate::config::env::env_file_path(
            &crate::paths::default_config_path(),
        ));
        #[cfg(any(test, feature = "test-helpers"))]
        if crate::oauth::uses_test_credentials() {
            return Self::with_keychain_and_file(memory::keychain(), file);
        }
        Self::with_keychain_and_file(Arc::new(Keychain), file)
    }

    fn with_keychain_and_file(keychain: Arc<dyn SecretStore>, file: file::File) -> Self {
        Self::default()
            .with_made_from(KEYCHAIN, keychain, MadeFrom::Builtin)
            .with_made_from(FILE, Arc::new(file), MadeFrom::Builtin)
            .with_made_from(
                OP,
                Arc::new(command::Command::one_password()),
                MadeFrom::Builtin,
            )
    }

    /// The built-in stores and the ones `config` adds.
    pub fn from_config(config: &SecretsConfig) -> Self {
        config
            .stores
            .iter()
            .fold(Self::builtin(), |stores, (id, store)| {
                stores.with_made_from(
                    id,
                    Arc::new(command::Command::new(
                        id,
                        store.command.clone(),
                        Duration::from_secs(store.timeout_secs),
                    )),
                    MadeFrom::Config(store.clone()),
                )
            })
    }

    /// These stores, keeping the values each store in `previous` that was
    /// made from the same thing gave. A store whose config changed starts
    /// with none, so it never stands in with the old store's value.
    pub(crate) fn keeping_values_of(mut self, previous: &Stores) -> Self {
        for entry in &mut self.stores {
            if entry.made_from == MadeFrom::Given {
                continue;
            }
            if let Some(old) = previous
                .stores
                .iter()
                .find(|old| old.id == entry.id && old.made_from == entry.made_from)
            {
                entry.last = Arc::clone(&old.last);
            }
        }
        self
    }

    /// Whether `server` refers to any store, so the caller can prepare what
    /// a store needs before the first read.
    pub fn refers(&self, server: &ServerConfig) -> bool {
        reference_values(server).any(|value| self.parse(value).is_some())
    }

    pub fn with(self, id: &str, store: Arc<dyn SecretStore>) -> Self {
        self.with_made_from(id, store, MadeFrom::Given)
    }

    fn with_made_from(
        mut self,
        id: &str,
        store: Arc<dyn SecretStore>,
        made_from: MadeFrom,
    ) -> Self {
        self.stores.retain(|entry| entry.id != id);
        self.stores.push(Entry {
            id: id.to_string(),
            store,
            made_from,
            last: Arc::default(),
        });
        self
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.stores.iter().find(|entry| entry.id == id)
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn SecretStore>> {
        self.entry(id).map(|entry| &entry.store)
    }

    /// Split `value` into a store and a name, when the whole value is a
    /// reference to a store that exists. Anything else, a URL or an ordinary
    /// value with a colon in it, is not a reference.
    pub fn parse<'a>(&self, value: &'a str) -> Option<(&'a str, &'a str)> {
        let (store, name) = value.split_once(':')?;
        self.get(store)
            .is_some_and(|found| found.accepts(name))
            .then_some((store, name))
    }

    /// The fields of `server` that hold a credential in the clear: `token` for
    /// the bearer token, and the names of the `env` entries that look like
    /// credentials. `server` must be as the file has it, before `$VAR`
    /// expansion.
    pub fn plaintext(&self, server: &ServerConfig) -> Vec<String> {
        let clear = |value: &str| is_literal(value) && self.parse(value).is_none();
        let mut fields: Vec<String> = server
            .env
            .iter()
            .filter(|(key, value)| looks_secret(key) && clear(value))
            .map(|(key, _)| key.clone())
            .collect();
        fields.sort();
        if server
            .auth_token
            .as_ref()
            .is_some_and(|token| clear(token.as_str()))
        {
            fields.insert(0, "token".to_string());
        }
        fields
    }

    /// Move the credentials typed into `server` to the store named `id` and
    /// leave references in their place: the bearer token, and the `env`
    /// values whose names say they are credentials. Returns each name stored
    /// with what it held before, so a change that is then refused can be
    /// undone with [`Stores::put_back`].
    ///
    /// A value the store will not take stays where it is, so a machine with no
    /// credential store keeps working the way it did.
    pub fn keep_staged(
        &self,
        id: &str,
        server_name: &str,
        server: &mut ServerConfig,
    ) -> Vec<(String, Option<SecretString>)> {
        let Some(store) = self.get(id) else {
            return Vec::new();
        };
        let mut kept = Vec::new();
        let mut put = |field: &str, value: &str| -> Option<String> {
            if !is_literal(value) || self.parse(value).is_some() {
                return None;
            }
            let name = name_for(server_name, field);
            // Without the old value there is no undoing this, so a store
            // that cannot be read is not written to.
            let before = match store.get(&name) {
                Ok(before) => before,
                Err(error) => {
                    tracing::warn!(server = %server_name, %error, "secret stays in the config file");
                    return None;
                }
            };
            match store.set(&name, &value.to_string().into()) {
                Ok(()) => {
                    // The first value seen under a name is the one to go
                    // back to, however often the name is written.
                    if !kept.iter().any(|(seen, _)| seen == &name) {
                        kept.push((name.clone(), before));
                    }
                    Some(reference(id, &name))
                }
                Err(error) => {
                    tracing::warn!(server = %server_name, %error, "secret stays in the config file");
                    None
                }
            }
        };
        if let Some(token) = &server.auth_token
            && let Some(reference) = put("token", token.as_str())
        {
            server.auth_token = Some(reference.into());
        }
        for (key, value) in &mut server.env {
            if looks_secret(key)
                && let Some(reference) = put(&env_field(key), value)
            {
                *value = reference;
            }
        }
        kept
    }

    /// Copy what the store named `id` holds for `old` to the names `new`
    /// goes by, and refer to it there. The old names stay until
    /// [`Stores::forget`], so nothing is lost if the change is not saved.
    /// Returns what [`Stores::keep_staged`] does.
    ///
    /// A key that cannot be read or written, and one whose new name is in
    /// `taken`, stays where it is and is still referred to there.
    pub fn rename_staged(
        &self,
        id: &str,
        old: &str,
        new: &str,
        server: &mut ServerConfig,
        taken: &HashSet<String>,
    ) -> Vec<(String, Option<SecretString>)> {
        let Some(store) = self.get(id) else {
            return Vec::new();
        };
        let mut moved = Vec::new();
        let mut copy = |field: &str, value: &str| -> Option<String> {
            let (_, name) = self.parse(value).filter(|(found, _)| *found == id)?;
            let to = name_for(new, field);
            if !stored_for(old, field, name) || taken.contains(&reference(id, &to)) {
                return None;
            }
            let copied = store.get(name).and_then(|value| {
                let Some(value) = value else { return Ok(None) };
                let before = store.get(&to)?;
                store.set(&to, &value)?;
                Ok(Some(before))
            });
            match copied {
                Ok(before) => {
                    moved.push((to.clone(), before?));
                    Some(reference(id, &to))
                }
                Err(error) => {
                    tracing::warn!(server = %new, %error, "secret stays under the old name");
                    None
                }
            }
        };
        if let Some(token) = &server.auth_token
            && let Some(reference) = copy("token", token.as_str())
        {
            server.auth_token = Some(reference.into());
        }
        for (key, value) in &mut server.env {
            if let Some(reference) = copy(&env_field(key), value) {
                *value = reference;
            }
        }
        moved
    }

    /// Undo [`Stores::keep_staged`] or [`Stores::rename_staged`] in the store
    /// named `id`: each name gets
    /// back what it held, or is removed when it held nothing.
    ///
    /// Returns the names that could not be put back.
    pub fn put_back(&self, id: &str, staged: Vec<(String, Option<SecretString>)>) -> Vec<String> {
        let Some(store) = self.get(id) else {
            return staged.into_iter().map(|(name, _)| name).collect();
        };
        let mut failed = Vec::new();
        for (name, before) in staged {
            let outcome = match &before {
                Some(value) => store.set(&name, value),
                None => store.remove(&name),
            };
            if let Err(error) = outcome {
                tracing::warn!(secret = %name, %error, "could not undo a stored secret");
                failed.push(name);
            }
        }
        failed
    }

    /// Remove what [`Stores::keep_staged`] stored for `server` and no server in
    /// `remaining`, the config as it now stands, refers to. A second account
    /// refers to the secrets of the server it was copied from, and those
    /// stay until the last of them is gone. A secret the person named
    /// themselves may serve other servers, so it is left alone.
    pub fn forget<'a>(
        &self,
        server_name: &str,
        server: &ServerConfig,
        remaining: impl IntoIterator<Item = &'a ServerConfig>,
    ) {
        fn fields(server: &ServerConfig) -> impl Iterator<Item = (Cow<'_, str>, &str)> {
            server
                .auth_token
                .iter()
                .map(|token| (Cow::Borrowed("token"), token.as_str()))
                .chain(
                    server
                        .env
                        .iter()
                        .map(|(key, value)| (env_field(key), value.as_str())),
                )
        }
        let in_use: HashSet<&str> = remaining
            .into_iter()
            .flat_map(|server| fields(server).map(|(_, value)| value))
            .collect();
        for (field, value) in fields(server) {
            if in_use.contains(value) {
                continue;
            }
            if let Some((id, name)) = self.parse(value)
                && WRITABLE.contains(&id)
                && stored_for(server_name, &field, name)
                && let Some(store) = self.get(id)
                && let Err(error) = store.remove(name)
            {
                tracing::warn!(server = %server_name, %error, "could not remove a stored secret");
            }
        }
    }

    /// The value `value` refers to, or `None` when it is not a reference.
    async fn follow(
        &self,
        value: &str,
        path: Option<&'static OsStr>,
    ) -> Result<Option<SecretString>, SecretError> {
        let Some((id, name)) = self.parse(value) else {
            return Ok(None);
        };
        let entry = self.entry(id).expect("parse checked the store");
        let store = Arc::clone(&entry.store);
        // The store stops itself at its own limit; this is the backstop.
        let limit = store.timeout() + Duration::from_secs(2);
        let owned = name.to_string();
        let read = tokio::task::spawn_blocking(move || store.get_on(&owned, path));
        let outcome = match tokio::time::timeout(limit, read).await {
            Err(_) => Err(SecretError::TimedOut {
                store: id.to_string(),
            }),
            Ok(Err(join)) => Err(SecretError::Unavailable {
                store: id.to_string(),
                reason: join.to_string(),
            }),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Ok(Ok(None))) => Err(SecretError::Missing {
                store: id.to_string(),
                name: name.to_string(),
            }),
            Ok(Ok(Ok(Some(secret)))) => Ok(secret),
        };
        match outcome {
            Ok(secret) => {
                entry.remember(name, Some(&secret));
                Ok(Some(secret))
            }
            // The store answered: the secret is gone, and so is the copy.
            Err(error @ (SecretError::Missing { .. } | SecretError::InvalidName(_))) => {
                entry.remember(name, None);
                Err(error)
            }
            // The store did not answer. A value it gave earlier still works.
            Err(error) => match entry.last(name) {
                Some(secret) => {
                    tracing::warn!(store = %id, %error, "using the value read earlier");
                    Ok(Some(secret))
                }
                None => Err(error),
            },
        }
    }

    /// `config` with every reference in it replaced by its value: the bearer
    /// token and the values of `env`. A config with no reference is returned
    /// as it is, and no store is touched. A store that runs a program finds
    /// it on `path`.
    pub async fn resolve_server<'a>(
        &self,
        config: &'a ServerConfig,
        path: Option<&'static OsStr>,
    ) -> Result<Cow<'a, ServerConfig>, SecretError> {
        let mut resolved = Cow::Borrowed(config);
        if let Some(token) = &config.auth_token
            && let Some(secret) = self.follow(token.as_str(), path).await?
        {
            resolved.to_mut().auth_token = Some(secret);
        }
        for (key, value) in &config.env {
            if let Some(secret) = self.follow(value, path).await? {
                resolved
                    .to_mut()
                    .env
                    .insert(key.clone(), secret.as_str().to_string());
            }
        }
        Ok(resolved)
    }
}

/// The stand-in for the Keychain under test.
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) mod memory {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    #[derive(Default)]
    pub(crate) struct Memory(Mutex<HashMap<String, String>>);

    impl SecretStore for Memory {
        fn get(&self, name: &str) -> Result<Option<SecretString>, SecretError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .map(SecretString::from))
        }
        fn set(&self, name: &str, value: &SecretString) -> Result<(), SecretError> {
            self.0
                .lock()
                .unwrap()
                .insert(name.to_string(), value.as_str().to_string());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<(), SecretError> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    /// The one store every `Stores::builtin` shares under test.
    pub(crate) fn keychain() -> Arc<Memory> {
        static KEYCHAIN: OnceLock<Arc<Memory>> = OnceLock::new();
        Arc::clone(KEYCHAIN.get_or_init(Arc::default))
    }
}

#[cfg(test)]
mod tests {
    use super::memory::Memory;
    use super::*;

    struct Locked;

    impl SecretStore for Locked {
        fn get(&self, _: &str) -> Result<Option<SecretString>, SecretError> {
            Err(SecretError::Unavailable {
                store: "vault".to_string(),
                reason: "it is locked".to_string(),
            })
        }
        fn set(&self, _: &str, _: &SecretString) -> Result<(), SecretError> {
            unreachable!()
        }
        fn remove(&self, _: &str) -> Result<(), SecretError> {
            unreachable!()
        }
    }

    fn stores() -> Stores {
        let memory = Memory::default();
        memory
            .set("github", &SecretString::from("ghp_value".to_string()))
            .unwrap();
        Stores::default()
            .with(KEYCHAIN, Arc::new(memory))
            .with("vault", Arc::new(Locked))
    }

    fn server(toml: &str) -> ServerConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn only_a_whole_value_naming_a_real_store_is_a_reference() {
        let stores = stores();
        assert_eq!(
            stores.parse("keychain:github"),
            Some(("keychain", "github"))
        );
        assert_eq!(stores.parse("https://example.com/mcp"), None);
        assert_eq!(stores.parse("unknown:github"), None);
        assert_eq!(stores.parse("keychain:"), None);
        assert_eq!(stores.parse("keychain:two words"), None);
        assert_eq!(stores.parse("Bearer keychain:github"), None);
        assert_eq!(reference(KEYCHAIN, "github"), "keychain:github");
    }

    #[tokio::test]
    async fn a_server_gets_the_values_its_references_name() {
        let config = server(
            r#"
command = "server"
auth_token = "keychain:github"

[env]
TOKEN = "keychain:github"
LEVEL = "debug:verbose"
"#,
        );
        let resolved = stores().resolve_server(&config, None).await.unwrap();
        assert_eq!(resolved.auth_token.as_ref().unwrap().as_str(), "ghp_value");
        assert_eq!(resolved.env["TOKEN"], "ghp_value");
        assert_eq!(resolved.env["LEVEL"], "debug:verbose");
        // The config the person wrote still holds the reference.
        assert_eq!(config.env["TOKEN"], "keychain:github");
    }

    #[tokio::test]
    async fn a_server_with_no_reference_touches_no_store() {
        let config = server("command = \"server\"\nauth_token = \"plain\"\n");
        let resolved = Stores::default()
            .with(KEYCHAIN, Arc::new(Locked))
            .resolve_server(&config, None)
            .await
            .unwrap();
        assert!(matches!(resolved, Cow::Borrowed(_)));
    }

    #[tokio::test]
    async fn a_reference_that_cannot_be_read_says_which_and_why() {
        let missing = server("command = \"server\"\nauth_token = \"keychain:absent\"\n");
        let error = stores().resolve_server(&missing, None).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "no secret named `absent` in keychain; run `plug secret set absent`"
        );

        let locked = server("command = \"server\"\n[env]\nKEY = \"vault:api\"\n");
        let error = stores().resolve_server(&locked, None).await.unwrap_err();
        assert_eq!(error.to_string(), "waiting for vault: it is locked");
    }

    #[tokio::test]
    async fn a_store_that_stops_answering_still_gives_the_value_it_gave() {
        struct Flaky(std::sync::atomic::AtomicBool);
        impl SecretStore for Flaky {
            fn get(&self, _: &str) -> Result<Option<SecretString>, SecretError> {
                if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    Err(SecretError::Unavailable {
                        store: "flaky".to_string(),
                        reason: "it is locked".to_string(),
                    })
                } else {
                    Ok(Some("first-read".to_string().into()))
                }
            }
            fn set(&self, _: &str, _: &SecretString) -> Result<(), SecretError> {
                unreachable!()
            }
            fn remove(&self, _: &str) -> Result<(), SecretError> {
                unreachable!()
            }
        }
        let stores = Stores::default().with("flaky", Arc::new(Flaky(Default::default())));
        let config = server("command = \"server\"\nauth_token = \"flaky:kept-across-lock\"\n");
        for _ in 0..2 {
            let resolved = stores.resolve_server(&config, None).await.unwrap();
            assert_eq!(resolved.auth_token.as_ref().unwrap().as_str(), "first-read");
        }
    }

    #[tokio::test]
    async fn only_a_store_made_as_before_gives_the_value_it_gave() {
        let dir = tempfile::tempdir().unwrap();
        let held = dir.path().join("held");
        std::fs::write(&held, "old-value\n").unwrap();
        let reading = |path: &std::path::Path| -> SecretsConfig {
            toml::from_str(&format!(
                "[stores.vault]\ncommand = [\"cat\", {:?}]\n",
                path.display().to_string()
            ))
            .unwrap()
        };
        let config = server("command = \"server\"\nauth_token = \"vault:token\"\n");
        let servers = crate::server::ServerManager::new();
        let token = |stores: Arc<Stores>| {
            let config = config.clone();
            async move {
                stores
                    .resolve_server(&config, None)
                    .await
                    .map(|resolved| resolved.auth_token.clone().unwrap().as_str().to_string())
            }
        };

        servers.set_secret_stores(Stores::from_config(&reading(&held)));
        assert_eq!(token(servers.secret_stores()).await.unwrap(), "old-value");
        std::fs::remove_file(&held).unwrap();

        servers.set_secret_stores(Stores::from_config(&reading(&held)));
        assert_eq!(token(servers.secret_stores()).await.unwrap(), "old-value");

        servers.set_secret_stores(Stores::from_config(&reading(&dir.path().join("moved"))));
        let error = token(servers.secret_stores()).await.unwrap_err();
        assert!(
            matches!(error, SecretError::Unavailable { ref store, .. } if store == "vault"),
            "{error:?}"
        );
    }

    #[test]
    fn a_command_in_config_is_a_store_and_one_password_references_are_whole() {
        let config: SecretsConfig =
            toml::from_str("[stores.bw]\ncommand = [\"bw\", \"get\", \"password\", \"{name}\"]\n")
                .unwrap();
        assert!(config.validate().is_empty());
        assert_eq!(config.stores["bw"].timeout_secs, 15);
        let stores = Stores::from_config(&config);
        assert_eq!(stores.parse("bw:github"), Some(("bw", "github")));
        assert_eq!(stores.parse("file:API_KEY"), Some(("file", "API_KEY")));
        assert_eq!(
            stores.parse("op://Private/My Item/password"),
            Some(("op", "//Private/My Item/password"))
        );
        assert_eq!(stores.parse("https://example.com/mcp"), None);

        let bad: SecretsConfig = toml::from_str(
            "[stores.keychain]\ncommand = [\"x\", \"{name}\"]\n[stores.Bad]\ncommand = [\"x\"]\ntimeout_secs = 0\n",
        )
        .unwrap();
        let errors = bad.validate().join("\n");
        assert!(errors.contains("`keychain` is taken"), "{errors}");
        assert!(errors.contains("lowercase letters"), "{errors}");
        assert!(errors.contains("where the secret's name goes"), "{errors}");
        assert!(errors.contains("between 1 and 120"), "{errors}");
    }

    #[test]
    fn typed_credentials_move_to_the_keychain_and_leave_references() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        let mut config = server(
            r#"
command = "server"
auth_token = "typed-token"

[env]
GITHUB_TOKEN = "typed-env"
LOG_LEVEL = "debug"
FROM_ENV = "$HOME_TOKEN"
OPENAI_API_KEY = "keychain:mine"
"#,
        );
        assert_eq!(stores.plaintext(&config), ["token", "GITHUB_TOKEN"]);
        let mut kept: Vec<String> = stores
            .keep_staged(KEYCHAIN, "my-server", &mut config)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        kept.sort();
        assert_eq!(kept, ["my-server.GITHUB_TOKEN", "my-server.token"]);
        assert_eq!(
            config.auth_token.as_ref().unwrap().as_str(),
            "keychain:my-server.token"
        );
        assert_eq!(
            config.env["GITHUB_TOKEN"],
            "keychain:my-server.GITHUB_TOKEN"
        );
        assert_eq!(config.env["LOG_LEVEL"], "debug");
        assert_eq!(config.env["FROM_ENV"], "$HOME_TOKEN");
        assert_eq!(config.env["OPENAI_API_KEY"], "keychain:mine");
        assert_eq!(
            memory.get("my-server.token").unwrap().unwrap().as_str(),
            "typed-token"
        );
        assert!(stores.plaintext(&config).is_empty());
        // A second pass has nothing left to move.
        assert!(
            stores
                .keep_staged(KEYCHAIN, "my-server", &mut config)
                .is_empty()
        );

        memory.set("mine", &"shared".to_string().into()).unwrap();
        let mut edited = config.clone();
        edited.auth_token = None;
        stores.forget("my-server", &config, [&edited]);
        assert!(memory.get("my-server.token").unwrap().is_none());
        assert!(memory.get("my-server.GITHUB_TOKEN").unwrap().is_some());
        stores.forget("my-server", &config, []);
        assert!(memory.get("my-server.GITHUB_TOKEN").unwrap().is_none());
        assert!(memory.get("mine").unwrap().is_some());
    }

    #[test]
    fn no_two_servers_or_fields_share_a_secret_name() {
        // A plain name is kept as it is.
        assert_eq!(name_for("github", "API_TOKEN"), "github.API_TOKEN");
        // Names that read alike once punctuation is replaced.
        assert_ne!(name_for("a.b", "token"), name_for("a-b", "token"));
        assert_ne!(name_for("a b", "token"), name_for("a.b", "token"));
        // A server name long enough to fill the whole name.
        let long = "s".repeat(80);
        let (one, two) = (name_for(&long, "API_TOKEN"), name_for(&long, "OTHER_KEY"));
        assert_ne!(one, two);
        for name in [one, two, name_for("a.b", "token")] {
            assert!(valid_name(&name), "{name}");
        }
    }

    #[test]
    fn a_secret_another_server_still_uses_is_not_removed() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        let mut original = server("command = \"server\"\nauth_token = \"typed-token\"\n");
        stores.keep_staged(KEYCHAIN, "workspace", &mut original);
        // A second account is a copy, references and all.
        let copy = original.clone();

        stores.forget("workspace", &original, [&copy]);
        assert!(memory.get("workspace.token").unwrap().is_some());
        // The copy is the last to go and takes the secret with it.
        stores.forget("workspace-personal", &copy, []);
        assert!(memory.get("workspace.token").unwrap().is_none());
    }

    /// Renaming to a name another server's secrets already go by must not
    /// replace them.
    #[test]
    fn a_rename_leaves_a_secret_another_server_uses() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        let mut renamed = server("command = \"server\"\nauth_token = \"one\"\n");
        stores.keep_staged(KEYCHAIN, "slack", &mut renamed);
        let mut other = server("command = \"server\"\nauth_token = \"two\"\n");
        stores.keep_staged(KEYCHAIN, "chat", &mut other);
        let taken = reference_values(&other).map(str::to_string).collect();

        let moved = stores.rename_staged(KEYCHAIN, "slack", "chat", &mut renamed, &taken);
        assert!(moved.is_empty());
        assert_eq!(renamed.auth_token.unwrap().as_str(), "keychain:slack.token");
        assert_eq!(memory.get("chat.token").unwrap().unwrap().as_str(), "two");
    }

    #[test]
    fn a_stored_secret_can_be_put_back_as_it_was() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        memory
            .set("github.token", &"working".to_string().into())
            .unwrap();
        let mut config =
            server("command = \"server\"\nauth_token = \"typed\"\n[env]\nAPI_KEY = \"new\"\n");
        let staged = stores.keep_staged(KEYCHAIN, "github", &mut config);
        assert_eq!(
            memory.get("github.token").unwrap().unwrap().as_str(),
            "typed"
        );

        assert!(stores.put_back(KEYCHAIN, staged).is_empty());
        assert_eq!(
            memory.get("github.token").unwrap().unwrap().as_str(),
            "working"
        );
        assert!(memory.get("github.API_KEY").unwrap().is_none());
    }

    #[test]
    fn the_bearer_token_and_an_env_entry_called_token_are_kept_apart() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        let read = |name: &str| memory.get(name).unwrap().map(|v| v.as_str().to_string());
        memory
            .set("github.token", &"working".to_string().into())
            .unwrap();
        let typed = || {
            server("command = \"server\"\nauth_token = \"bearer\"\n[env]\ntoken = \"from-env\"\n")
        };
        let mut config = typed();
        let staged = stores.keep_staged(KEYCHAIN, "github", &mut config);
        assert_eq!(staged.len(), 2);
        assert_eq!(read("github.token").as_deref(), Some("bearer"));
        let env_name = config.env["token"].split_once(':').unwrap().1.to_string();
        assert_ne!(env_name, "github.token");
        assert_eq!(read(&env_name).as_deref(), Some("from-env"));

        // Undone, the working key is back and the env entry's is gone.
        assert!(stores.put_back(KEYCHAIN, staged).is_empty());
        assert_eq!(read("github.token").as_deref(), Some("working"));
        assert_eq!(read(&env_name), None);

        // Removing the server removes both.
        let mut config = typed();
        stores.keep_staged(KEYCHAIN, "github", &mut config);
        stores.forget("github", &config, []);
        assert_eq!(read("github.token"), None);
        assert_eq!(read(&env_name), None);
    }

    #[test]
    fn no_two_fields_of_a_server_share_a_stored_name() {
        let memory = Arc::new(Memory::default());
        let stores = Stores::default().with(KEYCHAIN, memory.clone());
        // An entry spelled like the name another entry is stored under.
        let mut config = server(
            "command = \"server\"\nauth_token = \"a\"\n[env]\ntoken = \"b\"\n\"env.token\" = \"c\"\n\"env.env.token\" = \"d\"\n",
        );
        let staged = stores.keep_staged(KEYCHAIN, "github", &mut config);
        assert_eq!(staged.len(), 4);
        let mut values: Vec<String> = [&config.auth_token.clone().unwrap().as_str().to_string()]
            .into_iter()
            .chain(config.env.values())
            .map(|reference| {
                let name = reference.split_once(':').unwrap().1;
                memory.get(name).unwrap().unwrap().as_str().to_string()
            })
            .collect();
        values.sort();
        assert_eq!(values, ["a", "b", "c", "d"]);
        stores.forget("github", &config, []);
        assert!(
            staged
                .iter()
                .all(|(name, _)| memory.get(name).unwrap().is_none())
        );
    }

    #[test]
    fn a_store_that_refuses_leaves_the_value_where_it_was() {
        struct ReadOnly;
        impl SecretStore for ReadOnly {
            fn get(&self, _: &str) -> Result<Option<SecretString>, SecretError> {
                Ok(None)
            }
            fn set(&self, _: &str, _: &SecretString) -> Result<(), SecretError> {
                Err(SecretError::Unavailable {
                    store: KEYCHAIN.to_string(),
                    reason: "no credential store".to_string(),
                })
            }
            fn remove(&self, _: &str) -> Result<(), SecretError> {
                Ok(())
            }
        }
        let mut config = server("command = \"server\"\nauth_token = \"typed-token\"\n");
        let kept = Stores::default()
            .with(KEYCHAIN, Arc::new(ReadOnly))
            .keep_staged(KEYCHAIN, "s", &mut config);
        assert!(kept.is_empty());
        assert_eq!(config.auth_token.unwrap().as_str(), "typed-token");
    }

    #[test]
    fn credential_names_are_told_from_ordinary_settings() {
        for key in [
            "GITHUB_TOKEN",
            "api_key",
            "OPENAI_API_KEY",
            "DB_PASSWORD",
            "KEY",
        ] {
            assert!(looks_secret(key), "{key}");
        }
        for key in [
            "LOG_LEVEL",
            "PATH",
            "KEYBOARD",
            "PORT",
            "MONKEY_MODE",
            "OAUTH_CLIENT_ID",
            "OAUTH_KEYCHAIN_ACCOUNT",
            "TOKEN_URL",
            "SECRET_FILE",
        ] {
            assert!(!looks_secret(key), "{key}");
        }
    }

    #[test]
    fn names_are_limited_to_what_is_safe_to_print_and_pass_on() {
        assert!(valid_name("github.token-2_a"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("a b"));
        assert!(!valid_name(&"a".repeat(65)));
    }
}
