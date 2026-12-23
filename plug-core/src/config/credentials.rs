//! Which fields of a server's config hold credentials.
//!
//! Redacting, storing, resolving and scrubbing a server's secrets all go
//! through the two walks here. Both name every field of [`ServerConfig`], so
//! a new one does not compile until someone decides whether it holds a
//! credential.

use super::ServerConfig;

/// Where in a server's config a credential value sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CredentialField<'a> {
    /// The bearer token.
    Token,
    /// The `env` entry of this name.
    Env(&'a str),
}

/// Stand-in the daemon sends in place of a stored secret. Operator clients hand
/// it back untouched when they save, and [`ServerConfig::restore_redacted_secrets`]
/// swaps the real value in again, so editing a server preserves credentials it
/// never received. The value is deliberately legible in a text field: an editor
/// that renders it shows the user that something is being kept, not lost.
pub const REDACTED_SECRET: &str =
    "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

impl ServerConfig {
    /// Every value that may be a credential, or a reference to one.
    pub(crate) fn credentials(&self) -> impl Iterator<Item = (CredentialField<'_>, &str)> {
        let Self {
            auth_token,
            env,
            command: _,
            args: _,
            enabled: _,
            transport: _,
            protocol_mode: _,
            url: _,
            auth: _,
            oauth_client_id: _,
            oauth_scopes: _,
            timeout_secs: _,
            call_timeout_secs: _,
            max_concurrent: _,
            health_check_interval_secs: _,
            circuit_breaker_enabled: _,
            tool_renames: _,
            tool_groups: _,
            sandbox: _,
            spec: _,
            operations: _,
            token_in: _,
        } = self;
        auth_token
            .iter()
            .map(|token| (CredentialField::Token, token.as_str()))
            .chain(
                env.iter()
                    .map(|(key, value)| (CredentialField::Env(key), value.as_str())),
            )
    }

    /// Visit the values [`Self::credentials`] gives, to change them in place.
    /// A field `keep` answers `false` for is removed.
    pub(crate) fn retain_credentials(
        &mut self,
        mut keep: impl FnMut(CredentialField<'_>, &mut String) -> bool,
    ) {
        let Self {
            auth_token,
            env,
            command: _,
            args: _,
            enabled: _,
            transport: _,
            protocol_mode: _,
            url: _,
            auth: _,
            oauth_client_id: _,
            oauth_scopes: _,
            timeout_secs: _,
            call_timeout_secs: _,
            max_concurrent: _,
            health_check_interval_secs: _,
            circuit_breaker_enabled: _,
            tool_renames: _,
            tool_groups: _,
            sandbox: _,
            spec: _,
            operations: _,
            token_in: _,
        } = self;
        *auth_token = auth_token.take().and_then(|token| {
            let mut value = token.as_str().to_string();
            keep(CredentialField::Token, &mut value).then(|| value.into())
        });
        env.retain(|key, value| keep(CredentialField::Env(key), value));
    }

    /// Copy with credential material replaced by [`REDACTED_SECRET`].
    ///
    /// Environment values are redacted wholesale rather than by key-name
    /// heuristic, because a name-matching rule leaks every variable it fails to
    /// recognize; the keys stay in the clear since that is what an editor needs
    /// to render the list. `oauth_client_id` and `oauth_scopes` also stay: a
    /// client ID is a public identifier and scopes are names, while the OAuth
    /// secret lives in the credential store and never appears in this struct.
    #[must_use]
    pub fn redacted(&self) -> Self {
        let mut redacted = self.clone();
        redacted.retain_credentials(|_, value| {
            REDACTED_SECRET.clone_into(value);
            true
        });
        redacted
    }

    /// Swap [`REDACTED_SECRET`] placeholders back for the values `stored` holds.
    ///
    /// A placeholder with nothing stored behind it was never a real value, so it
    /// is dropped rather than written to disk.
    pub fn restore_redacted_secrets(&mut self, stored: Option<&Self>) {
        self.retain_credentials(|field, value| {
            if value != REDACTED_SECRET {
                return true;
            }
            let original =
                stored.and_then(|stored| stored.credentials().find(|(stored, _)| *stored == field));
            match original {
                Some((_, original)) => {
                    original.clone_into(value);
                    true
                }
                None => false,
            }
        });
    }
}
