//! `plug secret`: put a value in a secret store, or take it out.
//!
//! The value is read from a hidden prompt or from standard input. It is never
//! an argument, so it never reaches shell history or the process list, and no
//! command prints one back.

use std::io::{IsTerminal, Read};

use plug_core::secrets::{self, FILE, SecretError, Stores, WRITABLE};
use plug_core::types::SecretString;

use crate::ui;

#[derive(clap::Subcommand)]
pub(crate) enum SecretCommands {
    /// Store a value under a name; the value is asked for, never an argument
    Set {
        /// The name a server refers to it by, as `<store>:<name>`
        name: String,
        /// Where to keep it: `keychain`, or `file` for Plug's `.env` file
        #[arg(long, default_value = plug_core::secrets::KEYCHAIN)]
        store: String,
    },
    /// Remove a stored value
    Rm {
        /// The name it was stored under
        name: String,
        /// Where it is kept: `keychain` or `file`
        #[arg(long, default_value = plug_core::secrets::KEYCHAIN)]
        store: String,
    },
    /// Move the keys written in the config file to the Keychain
    Move,
}

pub(crate) async fn cmd_secret(
    config_path: Option<&std::path::PathBuf>,
    command: SecretCommands,
) -> anyhow::Result<()> {
    let stores = match super::config::load_editable_config(config_path) {
        Ok((path, config)) => Stores::from_config(&config.secrets, &path),
        Err(error) => {
            ui::print_warning_line(format!(
                "The settings file could not be read, so only the built-in stores are used: {error}"
            ));
            Stores::builtin(&plug_core::paths::resolve_config_path(config_path))
        }
    };
    match command {
        SecretCommands::Set { name, store } => {
            let name = checked(name)?;
            let found = writable(&stores, &store)?;
            let value = read_value(&name)?;
            found.set(&name, &value)?;
            ui::print_success_line(format!(
                "Stored `{name}` in {}. Use it in a server as `{}`.",
                place(&store),
                secrets::reference(&store, &name)
            ));
        }
        SecretCommands::Rm { name, store } => {
            let name = checked(name)?;
            writable(&stores, &store)?.remove(&name)?;
            ui::print_success_line(format!(
                "Removed `{name}` from {}. A running server keeps the value until it restarts.",
                place(&store)
            ));
        }
        SecretCommands::Move => move_keys(config_path).await?,
    }
    Ok(())
}

/// The store named `id`, if Plug can write to it.
fn writable(stores: &Stores, id: &str) -> anyhow::Result<std::sync::Arc<dyn secrets::SecretStore>> {
    match stores.get(id) {
        Some(store) if WRITABLE.contains(&id) => Ok(std::sync::Arc::clone(store)),
        Some(_) => anyhow::bail!("Plug only reads from `{id}`; store the value with its own tool"),
        None => anyhow::bail!("no store named `{id}`; use `{}`", WRITABLE.join("` or `")),
    }
}

fn place(store: &str) -> &'static str {
    if store == FILE {
        "Plug's .env file"
    } else {
        "the Keychain"
    }
}

/// Ask the running daemon to move every plaintext key in `config.toml` into
/// the Keychain atomically and replace it with a reference.
async fn move_keys(config_path: Option<&std::path::PathBuf>) -> anyhow::Result<()> {
    anyhow::ensure!(
        config_path.is_none(),
        "`plug secret move` works on the config Plug is running, not on --config"
    );
    crate::service::ensure_started(None).await?;
    let (moved, left) =
        match crate::ipc_client::operator(plug_core::ipc::OperatorRequest::MoveKeysToKeychain)
            .await
            .map_err(crate::ipc_client::IpcClientError::without_code)?
        {
            plug_core::ipc::IpcResponse::KeysMoved { moved, left } => (moved, left),
            other => return Err(crate::ipc_client::unexpected(other)),
        };
    if moved.is_empty() && left.is_empty() {
        ui::print_info_line("No keys are written in the config file.");
        return Ok(());
    }
    for name in moved {
        ui::print_success_line(format!("{name}: moved keys to the Keychain."));
    }
    for name in left {
        ui::print_warning_line(format!(
            "{name}: the Keychain did not take all keys; left in the config file."
        ));
    }
    Ok(())
}

fn checked(name: String) -> Result<String, SecretError> {
    if secrets::valid_name(&name) {
        Ok(name)
    } else {
        Err(SecretError::InvalidName(name))
    }
}

/// A hidden prompt at a terminal; otherwise standard input, so another
/// password manager can hand the value over without it being typed.
fn read_value(name: &str) -> anyhow::Result<SecretString> {
    let value = if std::io::stdin().is_terminal() {
        dialoguer::Password::new()
            .with_prompt(format!("Value for `{name}` (input hidden)"))
            .interact()?
    } else {
        let mut piped = String::new();
        std::io::stdin().read_to_string(&mut piped)?;
        piped
    };
    from_input(value)
}

/// The value as entered, without the line ending a pipe or a paste adds.
fn from_input(value: String) -> anyhow::Result<SecretString> {
    let value = value.trim_end_matches(['\r', '\n']);
    anyhow::ensure!(!value.is_empty(), "no value given; nothing was stored");
    Ok(value.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piped_value_loses_only_its_line_ending() {
        assert_eq!(from_input(" a b \r\n".into()).unwrap().as_str(), " a b ");
        assert!(from_input("\n".into()).is_err());
    }

    #[test]
    fn a_name_that_is_not_safe_is_refused_before_any_store_is_touched() {
        assert!(checked("github".into()).is_ok());
        assert!(matches!(
            checked("../x".into()),
            Err(SecretError::InvalidName(_))
        ));
    }
}
