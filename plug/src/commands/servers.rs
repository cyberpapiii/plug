use std::collections::HashMap;

use dialoguer::{Confirm, Input, Password, Select};

use crate::OutputFormat;
use crate::commands::config::load_editable_config;
use crate::ui::{can_prompt_interactively, cli_prompt_theme, print_info_line, print_success_line};
use crate::views::servers::{
    configured_servers_json, live_servers_json, print_configured_servers, print_live_servers,
};
use plug_core::config::{ServerConfig, TransportType};

#[derive(clap::Subcommand)]
pub(crate) enum ServerCommands {
    /// Add a server (prompts for anything not given)
    Add(AddServer),
    /// Remove a server from the config
    Remove {
        /// Server name
        name: Option<String>,
        /// Remove without asking
        #[arg(long)]
        yes: bool,
    },
    /// Add a server again for a second account, as <server>-<account>
    AddAccount {
        /// The server that is already configured
        server: String,
        /// A short name for the account: lowercase letters and digits
        account: String,
    },
    /// Change a server's command, URL, env, or auth
    Edit(EditServer),
    /// Switch a server on
    #[command(name = "on", alias = "enable")]
    Enable { name: Option<String> },
    /// Switch a server off; it stays in the settings file
    #[command(name = "off", alias = "disable")]
    Disable { name: Option<String> },
    /// Rename a server (carries over OAuth credentials, client rules, and watches)
    Rename {
        /// Current server name
        old_name: String,
        /// New server name
        new_name: String,
    },
}

// The settings both `add` and `edit` take. Clap would show a doc comment here
// as the command's help. The display orders leave `edit --unset-env` its
// place after `--env`.
#[derive(clap::Args, Debug, Default, PartialEq)]
pub(crate) struct ServerFields {
    /// Command that starts a stdio server
    #[arg(long, display_order = 0)]
    pub(crate) command: Option<String>,
    /// URL of an HTTP or SSE server
    #[arg(long, display_order = 1)]
    pub(crate) url: Option<String>,
    /// Comma-separated arguments for the command
    #[arg(long, value_delimiter = ',', display_order = 2)]
    pub(crate) args: Option<Vec<String>>,
    /// Environment variable as KEY=VALUE; repeat for more
    #[arg(long = "env", display_order = 3)]
    pub(crate) env: Vec<String>,
    /// Upstream transport: stdio, http, or sse
    #[arg(long, display_order = 5)]
    pub(crate) transport: Option<String>,
    /// Upstream auth for HTTP or SSE servers: none, bearer, or oauth
    #[arg(long, display_order = 6)]
    pub(crate) auth: Option<String>,
    /// Token sent as a bearer token (with --auth bearer)
    #[arg(long, display_order = 7)]
    pub(crate) bearer_token: Option<String>,
    /// Pre-registered OAuth client ID (with --auth oauth)
    #[arg(long, display_order = 8)]
    pub(crate) oauth_client_id: Option<String>,
    /// Comma-separated OAuth scopes to request
    #[arg(long, value_delimiter = ',', display_order = 9)]
    pub(crate) oauth_scopes: Option<Vec<String>>,
}

impl ServerFields {
    /// Whether the command line gave any of them, so nothing is asked for.
    fn any_set(&self) -> bool {
        *self != Self::default()
    }

    fn sets_sign_in(&self) -> bool {
        self.auth.is_some()
            || self.bearer_token.is_some()
            || self.oauth_client_id.is_some()
            || self.oauth_scopes.is_some()
    }

    /// Whether they sign in some way an API server cannot.
    fn sets_more_than_a_token(&self) -> bool {
        self.oauth_client_id.is_some()
            || self.oauth_scopes.is_some()
            || !matches!(self.auth.as_deref(), None | Some("none" | "bearer"))
    }

    /// Put what was given into `server`: only what its transport uses.
    fn apply(self, server: &mut ServerConfig) -> anyhow::Result<()> {
        if server.transport == TransportType::Stdio {
            if self.command.is_some() {
                server.command = self.command;
            }
            if let Some(args) = self.args {
                server.args = args;
            }
            server.env.extend(parse_env_assignments(&self.env)?);
            return Ok(());
        }
        if self.url.is_some() {
            server.url = self.url;
        }
        if server.transport == TransportType::OpenApi {
            if self.auth.as_deref() == Some("none") {
                server.auth_token = None;
            }
            if let Some(token) = self.bearer_token {
                server.auth_token = Some(token.into());
            }
        } else if let Some(selection) = noninteractive_remote_auth_selection(
            self.auth,
            self.bearer_token,
            self.oauth_client_id,
            self.oauth_scopes,
        )? {
            apply_remote_auth_selection(server, selection);
        }
        Ok(())
    }
}

#[derive(clap::Args, Debug, Default)]
pub(crate) struct AddServer {
    /// Server name
    pub(crate) name: Option<String>,
    #[command(flatten)]
    pub(crate) fields: ServerFields,
    /// Add the server switched off
    #[arg(long, display_order = 10)]
    pub(crate) disabled: bool,
    /// Turn an HTTP API into a server: the URL or file of its OpenAPI
    /// document. --url overrides where the API lives
    #[arg(long, value_name = "URL_OR_FILE", display_order = 11)]
    pub(crate) openapi: Option<String>,
    /// Comma-separated operations of the API to expose (with --openapi);
    /// `*` is a wildcard
    #[arg(long, value_delimiter = ',', display_order = 12)]
    pub(crate) operations: Vec<String>,
    /// Where the API wants the token from --bearer-token (with
    /// --openapi): `bearer`, `header:<name>`, or `query:<name>`. Left
    /// out, the OpenAPI document decides
    #[arg(long, value_name = "PLACE", display_order = 13)]
    pub(crate) token_in: Option<String>,
}

#[derive(clap::Args, Debug, Default)]
pub(crate) struct EditServer {
    /// Server name
    pub(crate) name: Option<String>,
    #[command(flatten)]
    pub(crate) fields: ServerFields,
    /// Comma-separated environment variable names to remove
    #[arg(long = "unset-env", value_delimiter = ',', display_order = 4)]
    pub(crate) unset_env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteAuthSelection {
    None,
    Bearer {
        token: String,
    },
    Oauth {
        client_id: Option<String>,
        scopes: Option<Vec<String>>,
    },
}

fn parse_scope_list(value: &str) -> Option<Vec<String>> {
    let scopes = value
        .split(',')
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if scopes.is_empty() {
        None
    } else {
        Some(scopes)
    }
}

fn parse_env_assignments(values: &[String]) -> anyhow::Result<HashMap<String, String>> {
    let mut env = HashMap::new();
    for assignment in values {
        let Some((key, value)) = assignment.split_once('=') else {
            anyhow::bail!("invalid env assignment `{assignment}`; expected KEY=VALUE");
        };
        let key = key.trim();
        if key.is_empty() {
            anyhow::bail!("invalid env assignment `{assignment}`; key cannot be empty");
        }
        env.insert(key.to_string(), value.to_string());
    }
    Ok(env)
}

fn parse_unset_env_names(values: &[String]) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    for raw in values {
        let name = raw.trim();
        if name.is_empty() {
            anyhow::bail!("invalid env key `{raw}`; name cannot be empty");
        }
        names.push(name.to_string());
    }
    Ok(names)
}

fn current_remote_auth_selection(server: &ServerConfig) -> RemoteAuthSelection {
    if server.is_oauth() {
        RemoteAuthSelection::Oauth {
            client_id: server.oauth_client_id.clone(),
            scopes: server.oauth_scopes.clone(),
        }
    } else if let Some(token) = &server.auth_token {
        RemoteAuthSelection::Bearer {
            token: token.as_str().to_string(),
        }
    } else {
        RemoteAuthSelection::None
    }
}

fn apply_remote_auth_selection(server: &mut ServerConfig, selection: RemoteAuthSelection) {
    match selection {
        RemoteAuthSelection::None => {
            server.auth = None;
            server.auth_token = None;
            server.oauth_client_id = None;
            server.oauth_scopes = None;
        }
        RemoteAuthSelection::Bearer { token } => {
            server.auth = None;
            server.auth_token = Some(token.into());
            server.oauth_client_id = None;
            server.oauth_scopes = None;
        }
        RemoteAuthSelection::Oauth { client_id, scopes } => {
            server.auth = Some("oauth".to_string());
            server.auth_token = None;
            server.oauth_client_id = client_id;
            server.oauth_scopes = scopes;
        }
    }
}

fn prompt_remote_auth_selection(
    server_name: &str,
    current: Option<&ServerConfig>,
) -> anyhow::Result<RemoteAuthSelection> {
    let existing = current.map(current_remote_auth_selection);
    let default = match existing.as_ref() {
        Some(RemoteAuthSelection::Bearer { .. }) => 1,
        Some(RemoteAuthSelection::Oauth { .. }) => 2,
        _ => 0,
    };
    let choice = Select::with_theme(&cli_prompt_theme())
        .with_prompt(format!("Auth for `{server_name}`"))
        .items(["none", "bearer token", "oauth (authorization-code + PKCE)"])
        .default(default)
        .interact()?;

    match choice {
        0 => Ok(RemoteAuthSelection::None),
        1 => {
            let initial = match existing {
                Some(RemoteAuthSelection::Bearer { token }) => token,
                _ => String::new(),
            };
            let token = Password::with_theme(&cli_prompt_theme())
                .with_prompt(if initial.is_empty() {
                    "Bearer token"
                } else {
                    "Bearer token (leave blank to keep current)"
                })
                .allow_empty_password(true)
                .with_confirmation("Confirm bearer token", "Tokens did not match")
                .interact()?;
            let token = if token.is_empty() { initial } else { token };
            if token.trim().is_empty() {
                anyhow::bail!("bearer token cannot be empty")
            }
            Ok(RemoteAuthSelection::Bearer { token })
        }
        _ => {
            let (initial_client_id, initial_scopes) = match existing {
                Some(RemoteAuthSelection::Oauth { client_id, scopes }) => (
                    client_id.unwrap_or_default(),
                    scopes.unwrap_or_default().join(", "),
                ),
                _ => (String::new(), String::new()),
            };
            let client_id: String = Input::with_theme(&cli_prompt_theme())
                .with_prompt("Pre-registered OAuth client ID (optional)")
                .with_initial_text(initial_client_id)
                .allow_empty(true)
                .interact_text()?;
            let scopes: String = Input::with_theme(&cli_prompt_theme())
                .with_prompt("OAuth scopes (comma-separated, optional)")
                .with_initial_text(initial_scopes)
                .allow_empty(true)
                .interact_text()?;
            Ok(RemoteAuthSelection::Oauth {
                client_id: if client_id.trim().is_empty() {
                    None
                } else {
                    Some(client_id.trim().to_string())
                },
                scopes: parse_scope_list(&scopes),
            })
        }
    }
}

fn noninteractive_remote_auth_selection(
    auth: Option<String>,
    bearer_token: Option<String>,
    oauth_client_id: Option<String>,
    oauth_scopes: Option<Vec<String>>,
) -> anyhow::Result<Option<RemoteAuthSelection>> {
    let inferred = match (
        auth.as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        bearer_token.as_ref(),
        oauth_client_id.as_ref(),
        oauth_scopes.as_ref(),
    ) {
        (Some("none"), None, None, None) => Some(RemoteAuthSelection::None),
        (Some("bearer"), _, _, _) | (None, Some(_), None, None) => {
            let token = bearer_token
                .filter(|token| !token.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("`--bearer-token` is required when auth is bearer")
                })?;
            Some(RemoteAuthSelection::Bearer { token })
        }
        (Some("oauth"), _, _, _) | (None, None, Some(_), _) | (None, None, None, Some(_)) => {
            if bearer_token.is_some() {
                anyhow::bail!("`--bearer-token` cannot be combined with oauth auth options");
            }
            Some(RemoteAuthSelection::Oauth {
                client_id: oauth_client_id.filter(|value| !value.trim().is_empty()),
                scopes: oauth_scopes.filter(|scopes| !scopes.is_empty()),
            })
        }
        (Some(other), _, _, _) => {
            anyhow::bail!("unsupported auth `{other}`; use `none`, `bearer`, or `oauth`")
        }
        (None, None, None, None) => None,
        (None, Some(_), _, _) => {
            anyhow::bail!("bearer auth options cannot be combined with oauth auth options")
        }
    };

    Ok(inferred)
}

fn parse_transport(value: &str, url: Option<&str>) -> anyhow::Result<TransportType> {
    match value {
        "stdio" if url.is_some() => anyhow::bail!(
            "`--url` only applies to HTTP or SSE upstream servers, not to `--transport stdio`"
        ),
        "stdio" => Ok(TransportType::Stdio),
        "http" => Ok(TransportType::Http),
        "sse" => Ok(TransportType::Sse),
        "openapi" => Ok(TransportType::OpenApi),
        other => anyhow::bail!(
            "unsupported transport `{other}`; use `stdio`, `http`, `sse`, or `openapi`"
        ),
    }
}

/// `stored` moved to another transport. HTTP and SSE describe a server the
/// same way; any other move keeps only the settings every transport has.
fn switch_transport(stored: ServerConfig, transport: TransportType) -> ServerConfig {
    let remote = [TransportType::Http, TransportType::Sse];
    if remote.contains(&stored.transport) && remote.contains(&transport) {
        return ServerConfig {
            transport,
            ..stored
        };
    }
    ServerConfig {
        transport,
        enabled: stored.enabled,
        protocol_mode: stored.protocol_mode,
        timeout_secs: stored.timeout_secs,
        call_timeout_secs: stored.call_timeout_secs,
        max_concurrent: stored.max_concurrent,
        health_check_interval_secs: stored.health_check_interval_secs,
        circuit_breaker_enabled: stored.circuit_breaker_enabled,
        tool_renames: stored.tool_renames,
        tool_groups: stored.tool_groups,
        ..Default::default()
    }
}

/// `name`, or the configured server picked at the prompt.
fn named_or_picked(
    config: &plug_core::config::Config,
    name: Option<String>,
    prompt: &str,
) -> anyhow::Result<String> {
    if let Some(name) = name {
        return Ok(name);
    }
    let mut names = config.servers.keys().cloned().collect::<Vec<_>>();
    names.sort();
    let index = Select::with_theme(&cli_prompt_theme())
        .with_prompt(prompt)
        .items(&names)
        .default(0)
        .interact()?;
    Ok(names.swap_remove(index))
}

fn split_args(typed: &str) -> Vec<String> {
    typed.split_whitespace().map(str::to_string).collect()
}

pub(crate) async fn cmd_server_command(
    config_path: Option<&std::path::PathBuf>,
    command: ServerCommands,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    match command {
        ServerCommands::Add(add) => cmd_server_add(config_path, add).await,
        ServerCommands::Remove { name, yes } => cmd_server_remove(config_path, name, yes).await,
        ServerCommands::AddAccount { server, account } => {
            cmd_server_add_account(config_path, server, account).await
        }
        ServerCommands::Edit(edit) => cmd_server_edit(config_path, edit, output).await,
        ServerCommands::Enable { name } => cmd_server_set_enabled(config_path, name, true).await,
        ServerCommands::Disable { name } => cmd_server_set_enabled(config_path, name, false).await,
        ServerCommands::Rename { old_name, new_name } => {
            cmd_server_rename(config_path, old_name, new_name).await
        }
    }
}

async fn cmd_server_rename(
    config_path: Option<&std::path::PathBuf>,
    old_name: String,
    new_name: String,
) -> anyhow::Result<()> {
    let result = super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::RenameServer {
            old_name: old_name.clone(),
            new_name: new_name.clone(),
        },
    )
    .await?;
    let final_name = result
        .server
        .map(|s| s.name)
        .unwrap_or_else(|| new_name.trim().to_string());
    print_success_line(format!("Renamed server `{old_name}` to `{final_name}`."));
    Ok(())
}

async fn cmd_server_add(
    config_path: Option<&std::path::PathBuf>,
    add: AddServer,
) -> anyhow::Result<()> {
    let AddServer {
        name,
        mut fields,
        disabled,
        openapi,
        operations,
        token_in,
    } = add;
    let (_path, config) = load_editable_config(config_path)?;
    let name = match name {
        Some(name) => name,
        None => Input::with_theme(&cli_prompt_theme())
            .with_prompt("Server name")
            .interact_text()?,
    };

    plug_core::operator::NameTaken::check(&config, &name)?;

    let non_interactive = fields.any_set() || openapi.is_some();
    if openapi.is_some() && !matches!(fields.transport.as_deref(), None | Some("openapi")) {
        anyhow::bail!("`--openapi` cannot be combined with another `--transport`");
    }
    if !operations.is_empty() && openapi.is_none() {
        anyhow::bail!("`--operations` only applies with `--openapi`");
    }
    if token_in.is_some() && openapi.is_none() {
        anyhow::bail!("`--token-in` only applies with `--openapi`");
    }
    let transport = match fields.transport.as_deref() {
        None if openapi.is_some() => TransportType::OpenApi,
        Some(value) => parse_transport(value, fields.url.as_deref())?,
        None if fields.command.is_some() => TransportType::Stdio,
        None if fields.url.is_some() => TransportType::Http,
        None => match Select::with_theme(&cli_prompt_theme())
            .with_prompt("Transport")
            .items(["stdio", "http", "sse"])
            .default(0)
            .interact()?
        {
            0 => TransportType::Stdio,
            1 => TransportType::Http,
            _ => TransportType::Sse,
        },
    };

    let mut server = ServerConfig {
        transport,
        enabled: !disabled,
        ..Default::default()
    };
    match server.transport {
        TransportType::Stdio => {
            if fields.sets_sign_in() {
                anyhow::bail!("remote auth flags only apply to HTTP or SSE upstream servers");
            }
            if fields.command.is_none() {
                fields.command = Some(
                    Input::with_theme(&cli_prompt_theme())
                        .with_prompt("Command")
                        .interact_text()?,
                );
            }
            if !non_interactive {
                let args: String = Input::with_theme(&cli_prompt_theme())
                    .with_prompt("Args (space-separated, optional)")
                    .allow_empty(true)
                    .interact_text()?;
                fields.args = Some(split_args(&args));
            }
        }
        TransportType::Http | TransportType::Sse => {
            if !fields.env.is_empty() {
                anyhow::bail!("`--env` only applies to stdio upstream servers");
            }
            if fields.url.is_none() {
                fields.url = Some(
                    Input::with_theme(&cli_prompt_theme())
                        .with_prompt("URL")
                        .interact_text()?,
                );
            }
            if !non_interactive {
                if !disabled {
                    server.enabled = Confirm::with_theme(&cli_prompt_theme())
                        .with_prompt("Enable immediately?")
                        .default(true)
                        .interact()?;
                }
                let selection = prompt_remote_auth_selection(&name, None)?;
                apply_remote_auth_selection(&mut server, selection);
            }
        }
        TransportType::OpenApi => {
            if fields.command.is_some() || fields.args.is_some() || !fields.env.is_empty() {
                anyhow::bail!("`--command`, `--args`, and `--env` only apply to stdio servers");
            }
            if fields.sets_more_than_a_token() {
                anyhow::bail!("an API server signs in with `--bearer-token`, not OAuth");
            }
            let spec = match openapi {
                Some(spec) => spec,
                None => Input::with_theme(&cli_prompt_theme())
                    .with_prompt("OpenAPI document (URL or file)")
                    .interact_text()?,
            };
            // The daemon reads the file from its own working directory, so a
            // relative path is pinned to where it is now.
            let spec = if spec.starts_with("http://") || spec.starts_with("https://") {
                spec
            } else {
                std::fs::canonicalize(&spec)
                    .map_err(|e| anyhow::anyhow!("could not read OpenAPI document '{spec}': {e}"))?
                    .to_string_lossy()
                    .into_owned()
            };
            server.spec = Some(spec);
            server.operations = operations;
            server.token_in = token_in;
            server.max_concurrent = plug_core::openapi::CALLS_AT_ONCE;
        }
    }
    fields.apply(&mut server)?;

    if server.transport == TransportType::OpenApi {
        // Read the document now, so a bad address or an API too large to
        // add whole is reported here and not later in a log.
        let document = plug_core::openapi::load(&name, &server).await?;
        print_info_line(format!(
            "{}: {} tools, calling {}",
            document.title,
            document.operations.len(),
            document.base_url
        ));
        if server.auth_token.is_some() {
            print_info_line(format!("The token goes {}", document.token_place));
        }
    }

    let oauth_enabled = server.is_oauth();
    super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::AddServer {
            name: name.clone(),
            server,
        },
    )
    .await?;
    print_success_line(format!("Added server `{name}`."));
    if oauth_enabled {
        print_info_line(format!(
            "Run `plug auth login --server {name}` after saving if this upstream needs authorization."
        ));
    }
    Ok(())
}

pub(crate) async fn cmd_server_remove(
    config_path: Option<&std::path::PathBuf>,
    name: Option<String>,
    yes: bool,
) -> anyhow::Result<()> {
    let (_path, config) = load_editable_config(config_path)?;
    if config.servers.is_empty() {
        print_info_line("No configured servers to remove.");
        return Ok(());
    }

    let name = named_or_picked(&config, name, "Select a server to remove")?;

    if !config.servers.contains_key(&name) {
        anyhow::bail!("unknown server `{name}`");
    }

    if !yes
        && !Confirm::with_theme(&cli_prompt_theme())
            .with_prompt(format!("Remove server `{name}`?"))
            .default(false)
            .interact()?
    {
        return Ok(());
    }

    super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::RemoveServer { name: name.clone() },
    )
    .await?;
    print_success_line(format!("Removed server `{name}`."));
    Ok(())
}

pub(crate) async fn cmd_server_add_account(
    config_path: Option<&std::path::PathBuf>,
    server: String,
    account: String,
) -> anyhow::Result<()> {
    let result = super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::AddAccount {
            server: server.clone(),
            account,
        },
    )
    .await?;
    let Some(added) = result.server else {
        anyhow::bail!("the daemon did not say what it added");
    };
    let name = added.name;
    print_success_line(format!("Added server `{name}`, a copy of `{server}`."));
    if added.oauth {
        print_info_line(format!(
            "Sign in with the other account: plug auth login --server {name}"
        ));
    } else {
        print_info_line(format!(
            "It uses the credentials of `{server}` until you change them: plug server edit {name}"
        ));
    }
    Ok(())
}

async fn cmd_server_edit(
    config_path: Option<&std::path::PathBuf>,
    edit: EditServer,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let EditServer {
        name,
        mut fields,
        unset_env,
    } = edit;
    let (_path, mut config) = load_editable_config(config_path)?;
    if config.servers.is_empty() {
        print_info_line("No configured servers to edit.");
        return Ok(());
    }
    if name.is_none() && matches!(output, OutputFormat::Json) {
        anyhow::bail!("`server edit --output json` requires `--name`");
    }
    let name = named_or_picked(&config, name, "Select a server to edit")?;

    let unset_env = parse_unset_env_names(&unset_env)?;
    let non_interactive = fields.any_set() || !unset_env.is_empty();
    let stored = config
        .servers
        .remove(&name)
        .ok_or_else(|| anyhow::anyhow!("unknown server `{name}`"))?;

    if matches!(output, OutputFormat::Json) && !non_interactive {
        // JSON mode never drops into interactive prompts; with no field
        // flags there is nothing to apply. Fail loudly instead of
        // silently echoing the unedited config as if the edit succeeded.
        anyhow::bail!(
            "`server edit --output json` requires at least one field flag \
             (e.g. `--command`, `--url`, `--env`); nothing to update for `{name}`"
        );
    }

    let mut server = match fields.transport.as_deref() {
        None => stored,
        Some(value) => match parse_transport(value, fields.url.as_deref())? {
            transport if transport == stored.transport => stored,
            TransportType::OpenApi => {
                anyhow::bail!("add an API server with `plug server add --openapi`")
            }
            transport => switch_transport(stored, transport),
        },
    };
    match server.transport {
        TransportType::Stdio => {
            if fields.sets_sign_in() || fields.url.is_some() {
                anyhow::bail!(
                    "remote auth and URL flags only apply to HTTP or SSE upstream servers"
                );
            }
            if non_interactive {
                if fields.transport.is_some()
                    && server.command.is_none()
                    && fields.command.is_none()
                {
                    anyhow::bail!(
                        "`--command` is required when switching a remote server to stdio"
                    );
                }
            } else {
                server.enabled = Confirm::with_theme(&cli_prompt_theme())
                    .with_prompt("Enabled?")
                    .default(server.enabled)
                    .interact()?;
                fields.command = Some(
                    Input::with_theme(&cli_prompt_theme())
                        .with_prompt("Command")
                        .with_initial_text(server.command.clone().unwrap_or_default())
                        .interact_text()?,
                );
                let args: String = Input::with_theme(&cli_prompt_theme())
                    .with_prompt("Args (space-separated)")
                    .with_initial_text(server.args.join(" "))
                    .allow_empty(true)
                    .interact_text()?;
                fields.args = Some(split_args(&args));
            }
        }
        TransportType::Http | TransportType::Sse => {
            if !fields.env.is_empty() || !unset_env.is_empty() {
                anyhow::bail!("env flags only apply to stdio upstream servers");
            }
            if non_interactive {
                if fields.transport.is_some() && server.url.is_none() && fields.url.is_none() {
                    anyhow::bail!(
                        "`--url` is required when switching a stdio server to HTTP or SSE"
                    );
                }
            } else {
                server.enabled = Confirm::with_theme(&cli_prompt_theme())
                    .with_prompt("Enabled?")
                    .default(server.enabled)
                    .interact()?;
                fields.url = Some(
                    Input::with_theme(&cli_prompt_theme())
                        .with_prompt("URL")
                        .with_initial_text(server.url.clone().unwrap_or_default())
                        .interact_text()?,
                );
                let selection = prompt_remote_auth_selection(&name, Some(&server))?;
                apply_remote_auth_selection(&mut server, selection);
            }
        }
        TransportType::OpenApi => {
            if fields.command.is_some()
                || fields.args.is_some()
                || !fields.env.is_empty()
                || !unset_env.is_empty()
                || fields.sets_more_than_a_token()
            {
                anyhow::bail!("an API server takes `--url` and `--bearer-token` only");
            }
            if !non_interactive {
                anyhow::bail!(
                    "edit an API server with `--url` or `--bearer-token`, or change \
                     `spec`, `operations`, and `token_in` in the config file"
                );
            }
        }
    }
    fields.apply(&mut server)?;
    for key in &unset_env {
        server.env.remove(key);
    }

    super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::UpdateServer {
            name: name.clone(),
            server: server.clone(),
        },
    )
    .await?;
    match output {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&edited_server_json(&server))?
        ),
        OutputFormat::Text => {
            print_success_line(format!("Updated server `{name}`."));
            if server.is_oauth() {
                print_info_line(format!(
                    "Run `plug auth login --server {name}` after saving if this upstream needs fresh authorization."
                ));
            }
        }
    }
    Ok(())
}

fn edited_server_json(server: &ServerConfig) -> serde_json::Value {
    serde_json::json!({
        "updated": true,
        "server": server.redacted(),
        "oauth_login_required": server.is_oauth(),
    })
}

pub(crate) async fn cmd_server_set_enabled(
    config_path: Option<&std::path::PathBuf>,
    name: Option<String>,
    enabled: bool,
) -> anyhow::Result<()> {
    let (_path, config) = load_editable_config(config_path)?;
    if config.servers.is_empty() {
        print_info_line("No configured servers found.");
        return Ok(());
    }

    let name = named_or_picked(
        &config,
        name,
        if enabled {
            "Select a server to enable"
        } else {
            "Select a server to disable"
        },
    )?;

    if !config.servers.contains_key(&name) {
        anyhow::bail!("unknown server `{name}`");
    }
    super::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::SetServerEnabled {
            name: name.clone(),
            enabled,
        },
    )
    .await?;
    if enabled {
        print_success_line(format!("{name} is on."));
    } else {
        print_success_line(format!("{name} is off."));
    }
    Ok(())
}

async fn prompt_server_actions(
    config_path: Option<&std::path::PathBuf>,
    output: &OutputFormat,
) -> anyhow::Result<bool> {
    let options = [
        "Done",
        "Add server",
        "Edit server",
        "Remove server",
        "Enable server",
        "Disable server",
    ];
    let selection = Select::with_theme(&cli_prompt_theme())
        .with_prompt("Choose action")
        .items(options)
        .default(0)
        .interact_opt()?;

    match selection {
        Some(1) => {
            cmd_server_add(config_path, AddServer::default()).await?;
            Ok(true)
        }
        Some(2) => {
            cmd_server_edit(config_path, EditServer::default(), output).await?;
            Ok(true)
        }
        Some(3) => {
            cmd_server_remove(config_path, None, false).await?;
            Ok(true)
        }
        Some(4) => {
            cmd_server_set_enabled(config_path, None, true).await?;
            Ok(true)
        }
        Some(5) => {
            cmd_server_set_enabled(config_path, None, false).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(crate) async fn cmd_server_list(
    config_path: Option<&std::path::PathBuf>,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let interactive = matches!(output, OutputFormat::Text) && can_prompt_interactively();

    loop {
        let (availability, live_status) = crate::ipc_client::query(
            plug_core::ipc::IpcRequest::Status,
            |response| match response {
                plug_core::ipc::IpcResponse::Status { servers, .. } => Some(servers),
                _ => None,
            },
        )
        .await;
        if let Some(servers) = live_status {
            let config = plug_core::config::load_config(config_path).ok();
            match output {
                OutputFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&live_servers_json(
                            servers,
                            config.as_ref(),
                            availability,
                        ))?
                    );
                    return Ok(());
                }
                OutputFormat::Text => print_live_servers(&servers, config.as_ref()),
            }
        } else {
            let config = plug_core::config::load_config(config_path)?;
            if matches!(output, OutputFormat::Text) {
                print_configured_servers(
                    &config,
                    availability,
                    crate::ipc_client::daemon_state().await
                        == crate::ipc_client::DaemonState::Starting,
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&configured_servers_json(&config, availability))?
                );
                return Ok(());
            }
        }

        if !interactive {
            break;
        }
        println!();
        if !prompt_server_actions(config_path, output).await? {
            break;
        }
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config_path(prefix: &str) -> std::path::PathBuf {
        plug_core::paths::test::scratch(prefix).join("config.toml")
    }

    fn stdio_server(command: &str) -> ServerConfig {
        ServerConfig {
            command: Some(command.to_string()),
            ..Default::default()
        }
    }

    fn remote_server() -> ServerConfig {
        ServerConfig {
            transport: TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn parse_scope_list_ignores_empty_entries() {
        assert_eq!(
            parse_scope_list("read, write, , profile"),
            Some(vec![
                "read".to_string(),
                "write".to_string(),
                "profile".to_string()
            ])
        );
        assert_eq!(parse_scope_list(" , "), None);
    }

    #[test]
    fn parse_env_assignments_rejects_invalid_values() {
        let error = parse_env_assignments(&["NO_EQUALS".to_string()]).unwrap_err();
        assert!(error.to_string().contains("expected KEY=VALUE"));

        let error = parse_env_assignments(&[" =value".to_string()]).unwrap_err();
        assert!(error.to_string().contains("key cannot be empty"));
    }

    #[test]
    fn parse_env_assignments_collects_key_values() {
        let env =
            parse_env_assignments(&["FOO=bar".to_string(), "TOKEN=abc=123".to_string()]).unwrap();
        assert_eq!(env.get("FOO").map(|value| value.as_str()), Some("bar"));
        assert_eq!(
            env.get("TOKEN").map(|value| value.as_str()),
            Some("abc=123")
        );
    }

    #[test]
    fn apply_remote_auth_selection_sets_bearer_fields() {
        let mut server = remote_server();
        apply_remote_auth_selection(
            &mut server,
            RemoteAuthSelection::Bearer {
                token: "secret".to_string(),
            },
        );
        assert_eq!(server.auth, None);
        assert_eq!(
            server.auth_token.as_ref().map(|s| s.as_str()),
            Some("secret")
        );
        assert_eq!(server.oauth_client_id, None);
        assert_eq!(server.oauth_scopes, None);
    }

    #[test]
    fn apply_remote_auth_selection_sets_oauth_fields() {
        let mut server = remote_server();
        apply_remote_auth_selection(
            &mut server,
            RemoteAuthSelection::Oauth {
                client_id: Some("client-123".to_string()),
                scopes: Some(vec!["read".to_string(), "write".to_string()]),
            },
        );
        assert_eq!(server.auth.as_deref(), Some("oauth"));
        assert!(server.auth_token.is_none());
        assert_eq!(server.oauth_client_id.as_deref(), Some("client-123"));
        assert_eq!(
            server.oauth_scopes,
            Some(vec!["read".to_string(), "write".to_string()])
        );
    }

    #[test]
    fn current_remote_auth_selection_prefers_oauth_state() {
        let mut server = remote_server();
        server.auth = Some("oauth".to_string());
        server.oauth_client_id = Some("client-123".to_string());
        server.oauth_scopes = Some(vec!["read".to_string()]);
        match current_remote_auth_selection(&server) {
            RemoteAuthSelection::Oauth { client_id, scopes } => {
                assert_eq!(client_id.as_deref(), Some("client-123"));
                assert_eq!(scopes, Some(vec!["read".to_string()]));
            }
            other => panic!("expected oauth selection, got {other:?}"),
        }
    }

    #[test]
    fn noninteractive_remote_auth_selection_infers_bearer() {
        let selection =
            noninteractive_remote_auth_selection(None, Some("secret".to_string()), None, None)
                .unwrap();
        assert_eq!(
            selection,
            Some(RemoteAuthSelection::Bearer {
                token: "secret".to_string()
            })
        );
    }

    #[test]
    fn noninteractive_remote_auth_selection_infers_oauth() {
        let selection = noninteractive_remote_auth_selection(
            None,
            None,
            Some("client-123".to_string()),
            Some(vec!["read".to_string(), "write".to_string()]),
        )
        .unwrap();
        assert_eq!(
            selection,
            Some(RemoteAuthSelection::Oauth {
                client_id: Some("client-123".to_string()),
                scopes: Some(vec!["read".to_string(), "write".to_string()])
            })
        );
    }

    #[test]
    fn noninteractive_remote_auth_selection_rejects_conflicting_flags() {
        let error = noninteractive_remote_auth_selection(
            Some("oauth".to_string()),
            Some("secret".to_string()),
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("`--bearer-token` cannot be combined with oauth auth options")
        );
    }

    #[test]
    fn noninteractive_remote_auth_selection_none_clears_auth() {
        let selection =
            noninteractive_remote_auth_selection(Some("none".to_string()), None, None, None)
                .unwrap();
        assert_eq!(selection, Some(RemoteAuthSelection::None));
    }

    #[tokio::test]
    async fn cmd_server_edit_requires_command_when_switching_remote_to_stdio() {
        let config_path = test_config_path("remote-to-stdio");
        let mut config = plug_core::config::Config::default();
        config.servers.insert("demo".to_string(), remote_server());
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        let error = cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    transport: Some("stdio".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("`--command` is required when switching a remote server to stdio")
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_requires_url_when_switching_stdio_to_remote() {
        let config_path = test_config_path("stdio-to-remote");
        let mut config = plug_core::config::Config::default();
        config
            .servers
            .insert("demo".to_string(), stdio_server("echo"));
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        let error = cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    transport: Some("http".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("`--url` is required when switching a stdio server to HTTP or SSE")
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_switches_remote_to_stdio_and_clears_remote_fields() {
        let config_path = test_config_path("switch-remote-to-stdio");
        let mut config = plug_core::config::Config::default();
        let mut server = remote_server();
        server.auth = Some("oauth".to_string());
        server.oauth_client_id = Some("client-123".to_string());
        server.oauth_scopes = Some(vec!["read".to_string()]);
        config.servers.insert("demo".to_string(), server);
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    command: Some("node".to_string()),
                    args: Some(vec!["server.js".to_string()]),
                    transport: Some("stdio".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap();

        let saved = plug_core::config::load_config(Some(&config_path)).unwrap();
        let saved_server = saved.servers.get("demo").unwrap();
        assert_eq!(saved_server.transport, TransportType::Stdio);
        assert_eq!(saved_server.command.as_deref(), Some("node"));
        assert_eq!(saved_server.args, vec!["server.js".to_string()]);
        assert!(saved_server.url.is_none());
        assert!(saved_server.auth.is_none());
        assert!(saved_server.auth_token.is_none());
        assert!(saved_server.oauth_client_id.is_none());
        assert!(saved_server.oauth_scopes.is_none());
    }

    #[tokio::test]
    async fn cmd_server_add_applies_stdio_env_assignments() {
        let config_path = test_config_path("add-stdio-env");

        cmd_server_add(
            Some(&config_path),
            AddServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    command: Some("node".to_string()),
                    args: Some(vec!["server.js".to_string()]),
                    env: vec!["FOO=bar".to_string(), "TOKEN=abc=123".to_string()],
                    transport: Some("stdio".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let saved = plug_core::config::load_config(Some(&config_path)).unwrap();
        let saved_server = saved.servers.get("demo").unwrap();
        assert_eq!(
            saved_server.env.get("FOO").map(|value| value.as_str()),
            Some("bar")
        );
        assert_eq!(
            saved_server.env.get("TOKEN").map(|value| value.as_str()),
            Some("abc=123")
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_updates_stdio_env_assignments() {
        let config_path = test_config_path("edit-stdio-env");
        let mut config = plug_core::config::Config::default();
        let mut server = stdio_server("node");
        server.env.insert("OLD".to_string(), "1".to_string());
        server.env.insert("KEEP".to_string(), "yes".to_string());
        config.servers.insert("demo".to_string(), server);
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                unset_env: vec!["OLD".to_string()],
                fields: ServerFields {
                    env: vec!["NEW=value".to_string(), "KEEP=still".to_string()],
                    ..Default::default()
                },
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap();

        let saved = plug_core::config::load_config(Some(&config_path)).unwrap();
        let saved_server = saved.servers.get("demo").unwrap();
        assert_eq!(
            saved_server.env.get("NEW").map(|value| value.as_str()),
            Some("value")
        );
        assert_eq!(
            saved_server.env.get("KEEP").map(|value| value.as_str()),
            Some("still")
        );
        assert!(!saved_server.env.contains_key("OLD"));
    }

    #[tokio::test]
    async fn cmd_server_edit_rejects_env_flags_for_remote_servers() {
        let config_path = test_config_path("remote-env-flags");
        let mut config = plug_core::config::Config::default();
        config.servers.insert("demo".to_string(), remote_server());
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        let error = cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    env: vec!["FOO=bar".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("env flags only apply to stdio upstream servers")
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_json_mode_persists_the_edit() {
        let config_path = test_config_path("edit-json-persists");
        let mut config = plug_core::config::Config::default();
        config
            .servers
            .insert("demo".to_string(), stdio_server("node"));
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        // JSON mode with a field flag must apply the change, not echo the
        // unedited config and return success (the review #8 regression).
        cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    command: Some("deno".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Json,
        )
        .await
        .unwrap();

        let saved = plug_core::config::load_config(Some(&config_path)).unwrap();
        let saved_server = saved.servers.get("demo").unwrap();
        assert_eq!(
            saved_server.command.as_deref(),
            Some("deno"),
            "JSON-mode edit must persist the new command"
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_json_mode_without_field_flags_errors() {
        let config_path = test_config_path("edit-json-no-flags");
        let mut config = plug_core::config::Config::default();
        config
            .servers
            .insert("demo".to_string(), stdio_server("node"));
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        let error = cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                ..Default::default()
            },
            &OutputFormat::Json,
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("requires at least one field flag"),
            "expected a structured-no-op error, got: {error}"
        );
    }

    #[tokio::test]
    async fn cmd_server_edit_json_mode_without_name_errors() {
        let config_path = test_config_path("edit-json-no-name");
        let mut config = plug_core::config::Config::default();
        config
            .servers
            .insert("demo".to_string(), stdio_server("node"));
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();

        // JSON mode must not drop into the interactive server picker; absent
        // --name it must fail with a clear error.
        let error = cmd_server_edit(
            Some(&config_path),
            EditServer {
                fields: ServerFields {
                    command: Some("deno".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &OutputFormat::Json,
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("requires `--name`"),
            "expected a missing-name error, got: {error}"
        );
    }

    #[test]
    fn a_url_with_the_stdio_transport_is_refused_for_what_it_is() {
        let error = parse_transport("stdio", Some("https://example.com/mcp")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("`--url` only applies to HTTP or SSE"),
            "{error}"
        );
    }

    fn json(server: ServerConfig) -> serde_json::Value {
        serde_json::to_value(server).unwrap()
    }

    /// Edit `stored` to `transport` with `fields`, and read back what was saved.
    async fn switched(
        stored: ServerConfig,
        transport: &str,
        fields: ServerFields,
    ) -> serde_json::Value {
        let config_path = test_config_path("switch");
        let mut config = plug_core::config::Config::default();
        config.servers.insert("demo".to_string(), stored);
        plug_core::operator::persist_config_atomic(&config_path, &config).unwrap();
        cmd_server_edit(
            Some(&config_path),
            EditServer {
                name: Some("demo".to_string()),
                fields: ServerFields {
                    transport: Some(transport.to_string()),
                    ..fields
                },
                ..Default::default()
            },
            &OutputFormat::Text,
        )
        .await
        .unwrap();
        let (_, mut saved) = load_editable_config(Some(&config_path)).unwrap();
        json(saved.servers.remove("demo").unwrap())
    }

    #[tokio::test]
    async fn switching_transport_leaves_nothing_of_the_old_one_behind() {
        let to_http = || ServerFields {
            url: Some("https://example.com/mcp".to_string()),
            ..Default::default()
        };
        let expected = json(ServerConfig {
            call_timeout_secs: 77,
            ..remote_server()
        });

        let mut stdio = stdio_server("node");
        stdio.args = vec!["server.js".to_string()];
        stdio.env.insert("TOKEN".to_string(), "x".to_string());
        stdio.call_timeout_secs = 77;
        assert_eq!(switched(stdio, "http", to_http()).await, expected);

        let api = ServerConfig {
            transport: TransportType::OpenApi,
            spec: Some("https://example.com/openapi.json".to_string()),
            operations: vec!["get_*".to_string()],
            token_in: Some("header:X-Key".to_string()),
            auth_token: Some("api-key".to_string().into()),
            call_timeout_secs: 77,
            ..Default::default()
        };
        assert_eq!(switched(api, "http", to_http()).await, expected);

        // HTTP and SSE are the same server at the same address.
        let mut remote = remote_server();
        remote.auth_token = Some("token".to_string().into());
        let sse = switched(remote.clone(), "sse", ServerFields::default()).await;
        assert_eq!(
            sse,
            json(ServerConfig {
                transport: TransportType::Sse,
                ..remote
            })
        );
    }

    #[test]
    fn json_output_never_prints_a_secret() {
        let mut server = stdio_server("node");
        server.env.insert("KEY".to_string(), "hunter2".to_string());
        server.auth_token = Some("hunter2".to_string().into());
        assert!(!edited_server_json(&server).to_string().contains("hunter2"));

        let mut config = plug_core::config::Config::default();
        config.servers.insert("demo".to_string(), server);
        let listed = configured_servers_json(
            &config,
            crate::ipc_client::DaemonQueryAvailability::Unreachable,
        );
        assert_eq!(listed["servers"]["demo"]["command"], "node");
        assert!(!listed.to_string().contains("hunter2"), "{listed}");
    }
}
