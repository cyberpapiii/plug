//! Daemon-owned operator mutations and atomic configuration persistence.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{
    Config, Known, RESERVED_NAME, ServerConfig, ToolBlock, TransportType, load_editable_config,
    validate_as_written,
};
use crate::tool_patterns::is_disabled_tool;

/// One change to the config file. The daemon applies it for the command
/// line and the app, which send it in [`crate::ipc::OperatorRequest::Mutate`];
/// the command line applies it itself to a file named with `--config`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OperatorMutation {
    AddServer {
        name: String,
        server: ServerConfig,
    },
    UpdateServer {
        name: String,
        server: ServerConfig,
    },
    RemoveServer {
        name: String,
    },
    /// Rename a configured server and update every config reference to it
    /// (client blocks, allow lists, disabled/priority tools, and watches).
    RenameServer {
        old_name: String,
        new_name: String,
    },
    /// Add servers found in other clients' settings, all or none, under the
    /// names [`crate::import::settle_names`] gives them.
    ImportServers {
        servers: Vec<crate::import::ImportedServer>,
    },
    /// Add a configured server again as `<server>-<account>`, for a second
    /// account. See `account_copy`.
    AddAccount {
        server: String,
        account: String,
    },
    SetServerEnabled {
        name: String,
        enabled: bool,
    },
    SetToolEnabled {
        tool: String,
        enabled: bool,
    },
    /// How a client is given its tools, by any name `plug link` takes for
    /// it. `auto` removes the client's own setting.
    SetLazyTools {
        client: String,
        setting: crate::types::LazyToolSetting,
    },
    /// The address a tunnel gives Plug and how clients on other devices
    /// sign in. An empty address removes it.
    SetRemoteAccess {
        #[serde(default)]
        public_base_url: Option<String>,
        auth_mode: crate::config::DownstreamAuthMode,
    },
    /// Whether clients and servers may use the MCP 2026-07-28 lifecycle.
    SetModernProtocol {
        clients: bool,
        servers: bool,
    },
    /// Give a client a name of the owner's choosing. An empty name removes it.
    RenameClient {
        key: String,
        name: String,
    },
    /// Say where a client runs. An empty place removes it.
    SetClientPlace {
        key: String,
        place: String,
    },
    /// Hand one client's settings to another, replacing what that one had.
    /// A client that signs in again arrives under a new key; this is how it
    /// keeps its name, its place and its server choices.
    MoveClientSettings {
        from: String,
        to: String,
    },
    /// Keep a client from a server or a tool, or let it back in.
    SetClientBlock {
        key: String,
        kind: ClientBlockKind,
        target: String,
        blocked: bool,
    },
    /// Watch a tool for change. See `crate::events`.
    AddWatch {
        watch: crate::events::WatchConfig,
    },
    SetEventExpiration {
        event: String,
        setting: String,
    },
    /// Stop watching, by event name (`<server>.<name>`).
    RemoveWatch {
        event: String,
    },
}

/// What a change does to the keys Plug stores for servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyChange {
    Nothing,
    /// Servers are added, with keys that may be typed into them.
    Added,
    /// This server is written again, with keys that may be typed into it.
    Written(String),
    /// This server gets another name.
    Renamed(String),
    /// This server goes.
    Removed(String),
}

impl OperatorMutation {
    /// Every change is listed: one that carries a server and is not known to
    /// would write the keys typed into it to the file in the clear.
    pub(crate) fn key_change(&self) -> KeyChange {
        match self {
            Self::AddServer { .. } | Self::ImportServers { .. } => KeyChange::Added,
            Self::UpdateServer { name, .. } => KeyChange::Written(name.clone()),
            Self::RenameServer { old_name, .. } => KeyChange::Renamed(old_name.clone()),
            Self::RemoveServer { name } => KeyChange::Removed(name.clone()),
            // The second account refers to the keys of the first.
            Self::AddAccount { .. }
            | Self::SetServerEnabled { .. }
            | Self::SetToolEnabled { .. }
            | Self::SetLazyTools { .. }
            | Self::SetRemoteAccess { .. }
            | Self::SetModernProtocol { .. }
            | Self::RenameClient { .. }
            | Self::SetClientPlace { .. }
            | Self::MoveClientSettings { .. }
            | Self::SetClientBlock { .. }
            | Self::AddWatch { .. }
            | Self::SetEventExpiration { .. }
            | Self::RemoveWatch { .. } => KeyChange::Nothing,
        }
    }
}

/// What a per-client block names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientBlockKind {
    /// A whole upstream server, by its name in the config.
    Server,
    /// A tool, by the name Plug lists it under. It is stored by its server
    /// and that server's name for it. A name with `*` in it, or one Plug
    /// lists no tool under, is stored as a rule over listed names.
    Tool,
    /// A server on the client's allow list. `blocked` puts it on the list
    /// and its absence takes it off. A client with anything on its allow
    /// list gets only what the list names.
    AllowedServer,
    /// A tool on the client's allow list, by the name Plug lists it under,
    /// stored by its server and that server's name for it.
    AllowedTool,
    /// The allow list itself; the target is not read. `blocked` starts one
    /// holding every server the client gets now, and its absence ends it,
    /// keeping the client from the servers that were not on it. Either way
    /// the client goes on getting what it got: what changes is whether a
    /// server added later reaches it.
    AllowList,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorServerSummary {
    pub name: String,
    pub enabled: bool,
    pub transport: TransportType,
    pub oauth: bool,
}

impl OperatorServerSummary {
    pub fn from_config(name: String, server: &ServerConfig) -> Self {
        Self {
            name,
            enabled: server.enabled,
            transport: server.transport.clone(),
            oauth: server.is_oauth(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorMutationResult {
    pub server: Option<OperatorServerSummary>,
    /// Disabled-tool patterns after the mutation, for `SetToolEnabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_tools: Option<Vec<String>>,
    /// The servers `ImportServers` added, under the names they went in as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<Vec<OperatorServerSummary>>,
}

impl OperatorMutationResult {
    fn server(summary: Option<OperatorServerSummary>) -> Self {
        Self {
            server: summary,
            disabled_tools: None,
            imported: None,
        }
    }

    /// The names of the servers the change wrote.
    pub(crate) fn servers(&self) -> Vec<String> {
        self.server
            .iter()
            .chain(self.imported.iter().flatten())
            .map(|server| server.name.clone())
            .collect()
    }
}

pub fn apply_operator_mutation(
    path: &Path,
    mutation: OperatorMutation,
) -> anyhow::Result<(Config, OperatorMutationResult)> {
    apply_operator_mutation_knowing(path, mutation, &Offline)
}

/// A server by this name is in the config already.
#[derive(Debug, thiserror::Error)]
#[error("server `{0}` already exists")]
pub struct NameTaken(pub String);

impl NameTaken {
    /// The IPC error code the daemon refuses a taken name with, so the app
    /// can tell it apart without reading the message.
    pub const CODE: &'static str = "SERVER_NAME_TAKEN";

    /// Refuse `name` when `config` already has a server by it.
    pub fn check(config: &Config, name: &str) -> Result<(), Self> {
        if config.servers.contains_key(name) {
            Err(Self(name.to_string()))
        } else {
            Ok(())
        }
    }

    /// [`Self::CODE`] when `error` is a taken name, else `otherwise`.
    pub fn code_or<'a>(error: &anyhow::Error, otherwise: &'a str) -> &'a str {
        if error.chain().any(|cause| cause.is::<Self>()) {
            Self::CODE
        } else {
            otherwise
        }
    }
}

/// Refuse `name` for a server new to `config`: one it has already, or the
/// one Plug lists its own tools under.
pub(crate) fn check_new_name(config: &Config, name: &str) -> anyhow::Result<()> {
    if name == RESERVED_NAME {
        anyhow::bail!("a server cannot be named `{RESERVED_NAME}`");
    }
    Ok(NameTaken::check(config, name)?)
}

/// What the running servers tell a change to the config.
pub trait Live {
    /// The server and the server's own name behind a name Plug lists a tool
    /// under, when a tool is listed under it.
    fn tool_behind(&self, listed: &str) -> Option<(String, String)>;
    /// The name `server` reports for itself, once it has connected.
    fn reported_name(&self, server: &str) -> Option<String>;
    /// The names of `server`'s tools as Plug lists them, before a prefix is
    /// added, once it has connected.
    fn tools_of(&self, _server: &str) -> Option<Vec<String>> {
        None
    }
    /// Refuse a watch the running servers show cannot work, so the owner
    /// hears about a wrong tool name now and not from a log later.
    fn check_watch(&self, _watch: &crate::events::WatchConfig) -> anyhow::Result<()> {
        Ok(())
    }
}

/// No server is running.
pub struct Offline;

impl Live for Offline {
    fn tool_behind(&self, _listed: &str) -> Option<(String, String)> {
        None
    }
    fn reported_name(&self, _server: &str) -> Option<String> {
        None
    }
}

/// [`apply_operator_mutation`] by a caller that knows the servers: a tool
/// block is stored by server and tool, blocks written by listed name before
/// that was possible are stored that way too, and a second account of a
/// server gets the tool groups the server is known by.
pub fn apply_operator_mutation_knowing(
    path: &Path,
    mutation: OperatorMutation,
    live: &dyn Live,
) -> anyhow::Result<(Config, OperatorMutationResult)> {
    let mut config = load_editable_config(path)?;
    let result = change(&mut config, mutation, live)?;
    persist_config_atomic(path, &config)?;
    Ok((config, result))
}

/// Make one change to `config`, a file as it is written. Nothing is saved.
pub(crate) fn change(
    config: &mut Config,
    mutation: OperatorMutation,
    live: &dyn Live,
) -> anyhow::Result<OperatorMutationResult> {
    pin_tool_blocks(config, live);
    Ok(match mutation {
        OperatorMutation::AddServer { name, mut server } => {
            check_new_name(config, &name)?;
            config.http.refuse_plug_itself(&name, &server)?;
            // A new server has nothing stored behind a placeholder, so this only
            // drops one that came back from a redacted read of another server.
            server.restore_redacted_secrets(None);
            let summary = OperatorServerSummary::from_config(name.clone(), &server);
            config.servers.insert(name, server);
            OperatorMutationResult::server(Some(summary))
        }
        OperatorMutation::UpdateServer { name, mut server } => {
            let Some(stored) = config.servers.get(&name) else {
                anyhow::bail!("unknown server `{name}`");
            };
            // Clients read this server redacted, so untouched secrets arrive as
            // placeholders. Put the stored values back before they are written.
            server.restore_redacted_secrets(Some(stored));
            config.http.refuse_plug_itself(&name, &server)?;
            let summary = OperatorServerSummary::from_config(name.clone(), &server);
            config.servers.insert(name, server);
            OperatorMutationResult::server(Some(summary))
        }
        OperatorMutation::RemoveServer { name } => {
            if !config.forget_server(&name) {
                anyhow::bail!("unknown server `{name}`");
            }
            OperatorMutationResult::server(None)
        }
        OperatorMutation::RenameServer { old_name, new_name } => {
            let summary = rename_server(config, &old_name, &new_name, live)?;
            OperatorMutationResult::server(Some(summary))
        }
        OperatorMutation::ImportServers { mut servers } => {
            for imported in &mut servers {
                imported.server.restore_redacted_secrets(None);
                config
                    .http
                    .refuse_plug_itself(&imported.name, &imported.server)?;
            }
            let imported = crate::import::add_to_config(config, servers)
                .into_iter()
                .map(|name| {
                    let server = &config.servers[&name];
                    OperatorServerSummary::from_config(name, server)
                })
                .collect();
            OperatorMutationResult {
                imported: Some(imported),
                ..OperatorMutationResult::server(None)
            }
        }
        OperatorMutation::AddAccount { server, account } => {
            let reported = live.reported_name(&server);
            let (name, copy) = account_copy(config, &server, reported.as_deref(), &account)?;
            let summary = OperatorServerSummary::from_config(name.clone(), &copy);
            config.servers.insert(name, copy);
            OperatorMutationResult::server(Some(summary))
        }
        OperatorMutation::SetServerEnabled { name, enabled } => {
            let server = config
                .servers
                .get_mut(&name)
                .ok_or_else(|| anyhow::anyhow!("unknown server `{name}`"))?;
            server.enabled = enabled;
            OperatorMutationResult::server(Some(OperatorServerSummary::from_config(name, server)))
        }
        OperatorMutation::SetToolEnabled { tool, enabled } => {
            set_tool_enabled(config, &tool, enabled)?;
            OperatorMutationResult {
                disabled_tools: Some(config.disabled_tools.clone()),
                ..OperatorMutationResult::server(None)
            }
        }
        OperatorMutation::SetLazyTools { client, setting } => {
            set_lazy_tools(config, &client, setting)?;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::SetRemoteAccess {
            public_base_url,
            auth_mode,
        } => {
            config.http.public_base_url = public_base_url
                .map(|url| url.trim().trim_end_matches('/').to_string())
                .filter(|url| !url.is_empty());
            config.http.auth_mode = auth_mode;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::SetModernProtocol { clients, servers } => {
            config.http.modern_downstream_enabled = clients;
            config.modern_upstream_enabled = servers;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::RenameClient { key, name } => {
            label_client(config, &key, &name, ClientLabel::Name)?;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::SetClientPlace { key, place } => {
            label_client(config, &key, &place, ClientLabel::Place)?;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::MoveClientSettings { from, to } => {
            move_client_settings(config, &from, &to)?;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::SetClientBlock {
            key,
            kind,
            target,
            blocked,
        } => {
            set_client_block(config, &key, kind, &target, blocked, live)?;
            OperatorMutationResult::server(None)
        }
        OperatorMutation::AddWatch { watch } => {
            live.check_watch(&watch)?;
            config.events.watch.push(watch);
            let errors = config.validate_watches();
            if !errors.is_empty() {
                anyhow::bail!(errors.join("; "));
            }
            OperatorMutationResult::server(None)
        }
        OperatorMutation::SetEventExpiration { event, setting } => {
            if event == crate::config::SLACK_EVENT_NAME && config.http.slack_events.is_none() {
                anyhow::bail!("Slack events are not configured");
            }
            config.events.expiration.insert(event, setting);
            let errors = config.events.validate();
            if !errors.is_empty() {
                anyhow::bail!(errors.join("; "));
            }
            OperatorMutationResult::server(None)
        }
        OperatorMutation::RemoveWatch { event } => {
            config.events.expiration.remove(&event);
            let before = config.events.watch.len();
            config
                .events
                .watch
                .retain(|watch| watch.event_name() != event);
            if config.events.watch.len() == before {
                anyhow::bail!("no watch named `{event}`");
            }
            OperatorMutationResult::server(None)
        }
    })
}

/// Save the file with every tool block that can be stored by server and
/// tool stored that way, and nothing else changed.
pub fn pin_tool_blocks_in_file(path: &Path, live: &dyn Live) -> anyhow::Result<Config> {
    let mut config = load_editable_config(path)?;
    pin_tool_blocks(&mut config, live);
    persist_config_atomic(path, &config)?;
    Ok(config)
}

/// The longest account label. It becomes part of every tool name.
const MAX_ACCOUNT_LABEL: usize = 24;

/// A second account for a server is the same server under another name.
///
/// The copy keeps the command, URL, and settings, secrets included, because
/// only this side can read them. OAuth sign-ins are stored by server name, so
/// the copy starts signed out and signs in on its own. Tool groups keep their
/// shape with the account added, so `Gmail` becomes `GmailPersonal` and the
/// two accounts never share a tool name. A server with no groups of its own
/// starts from the ones Plug gives it, known by `reported`, its own name.
fn account_copy(
    config: &Config,
    server: &str,
    reported: Option<&str>,
    account: &str,
) -> anyhow::Result<(String, ServerConfig)> {
    let source = config
        .servers
        .get(server)
        .ok_or_else(|| anyhow::anyhow!("unknown server `{server}`"))?;
    let label = account.trim();
    let fits = !label.is_empty()
        && label.len() <= MAX_ACCOUNT_LABEL
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && label.starts_with(|c: char| c.is_ascii_lowercase());
    if !fits {
        anyhow::bail!(
            "an account name is lowercase letters and digits, starts with a letter, and is at most {MAX_ACCOUNT_LABEL} long"
        );
    }
    let name = format!("{server}-{label}");
    NameTaken::check(config, &name)?;

    let mut copy = source.clone();
    let mut groups = crate::tool_naming::group_rules(server, source, reported).unwrap_or_default();
    let suffix = crate::tool_naming::format_server_prefix(label);
    for group in &mut groups {
        group.prefix.push_str(&suffix);
    }
    copy.tool_groups = groups;
    Ok((name, copy))
}

/// Turn one tool on or off by editing `disabled_tools`.
///
/// Disabling appends the exact merged tool name. Enabling drops every exact
/// entry for it, then fails if a surviving wildcard still covers the tool:
/// the config format cannot express "this pattern except one tool", so
/// silently widening the pattern would switch on tools nobody asked for.
fn set_tool_enabled(config: &mut Config, tool: &str, enabled: bool) -> anyhow::Result<()> {
    if tool.trim().is_empty() {
        anyhow::bail!("tool name is required");
    }
    if enabled {
        config
            .disabled_tools
            .retain(|pattern| !pattern.eq_ignore_ascii_case(tool));
        if let Some(pattern) = config
            .disabled_tools
            .iter()
            .find(|pattern| is_disabled_tool(std::slice::from_ref(*pattern), tool))
        {
            anyhow::bail!(
                "`{tool}` stays off because the pattern `{pattern}` covers it; remove that pattern to turn it back on"
            );
        }
    } else if !config
        .disabled_tools
        .iter()
        .any(|pattern| pattern.eq_ignore_ascii_case(tool))
    {
        config.disabled_tools.push(tool.to_string());
        config.disabled_tools.sort();
    }
    Ok(())
}

/// Store `setting` for `client` under its slug, replacing an entry under
/// any of its other names, which would otherwise still apply.
fn set_lazy_tools(
    config: &mut Config,
    client: &str,
    setting: crate::types::LazyToolSetting,
) -> anyhow::Result<()> {
    use crate::clients::ClientTarget;
    let target: ClientTarget = client
        .parse()
        .map_err(|error: String| anyhow::anyhow!(error))?;
    config
        .lazy_tools
        .clients
        .retain(|name, _| name.parse::<ClientTarget>().ok() != Some(target));
    if setting != crate::types::LazyToolSetting::Auto {
        config
            .lazy_tools
            .clients
            .insert(target.slug().to_string(), setting);
    }
    Ok(())
}

fn move_client_settings(config: &mut Config, from: &str, to: &str) -> anyhow::Result<()> {
    let (from, to) = (from.trim(), to.trim());
    if from.is_empty() || to.is_empty() {
        anyhow::bail!("client key is required");
    }
    if from == to {
        anyhow::bail!("a client cannot take over its own settings");
    }
    match config.clients.remove(from) {
        Some(settings) => {
            config.clients.insert(to.to_string(), settings);
        }
        // The old client had nothing of its own, so neither does the new one.
        None => {
            config.clients.remove(to);
        }
    }
    Ok(())
}

/// The longest name a client can be given. Long enough for any product name,
/// short enough to fit a row.
const CLIENT_NAME_MAX_CHARS: usize = 60;

/// The two things the owner types about a client.
#[derive(Clone, Copy)]
enum ClientLabel {
    Name,
    Place,
}

/// Name a client, or with an empty name go back to the one Plug works out.
///
/// The key is not checked against connected clients: a name is set once and
/// has to hold while its client is closed.
fn label_client(
    config: &mut Config,
    key: &str,
    text: &str,
    label: ClientLabel,
) -> anyhow::Result<()> {
    let key = key.trim();
    let text = text.trim();
    let what = match label {
        ClientLabel::Name => "name",
        ClientLabel::Place => "place",
    };
    if key.is_empty() {
        anyhow::bail!("client key is required");
    }
    if text.chars().count() > CLIENT_NAME_MAX_CHARS {
        anyhow::bail!("a client {what} can be at most {CLIENT_NAME_MAX_CHARS} characters");
    }
    if text.chars().any(char::is_control) {
        anyhow::bail!("a client {what} cannot contain control characters");
    }
    let slot = |settings: &mut crate::config::ClientSettings, value: Option<String>| match label {
        ClientLabel::Name => settings.name = value,
        ClientLabel::Place => settings.place = value,
    };
    if text.is_empty() {
        if let Some(settings) = config.clients.get_mut(key) {
            slot(settings, None);
            if settings.is_empty() {
                config.clients.remove(key);
            }
        }
    } else {
        slot(
            config.clients.entry(key.to_string()).or_default(),
            Some(text.to_string()),
        );
    }
    Ok(())
}

/// Keep a client from a server or a tool, or let it back in.
///
/// Like a name, a block is stored under a key that need not be connected. A
/// server has to be one in the config to be blocked, so a typo cannot sit
/// there looking like a block; anything can be unblocked, so a block on a
/// server since removed can still be cleared.
fn set_client_block(
    config: &mut Config,
    key: &str,
    kind: ClientBlockKind,
    target: &str,
    blocked: bool,
    live: &dyn Live,
) -> anyhow::Result<()> {
    let key = key.trim();
    let target = target.trim();
    if key.is_empty() {
        anyhow::bail!("client key is required");
    }
    if target.is_empty() || target.chars().any(char::is_control) {
        anyhow::bail!("name the server or tool to block");
    }
    if blocked
        && matches!(
            kind,
            ClientBlockKind::Server | ClientBlockKind::AllowedServer
        )
        && !config.servers.contains_key(target)
    {
        anyhow::bail!("no server is called `{target}`; run `plug servers` to see their names");
    }
    let settings = config.clients.entry(key.to_string()).or_default();
    // Taking the last entry off an allow list leaves an empty list, not
    // none: the client gets nothing, where no list would give it everything.
    let had_allow_list = settings.has_allow_list();
    match kind {
        ClientBlockKind::Server => {
            let list = &mut settings.blocked_servers;
            list.retain(|existing| existing != target);
            if blocked {
                list.push(target.to_string());
                list.sort();
            }
        }
        ClientBlockKind::Tool => {
            let named = ToolBlock::Named(target.to_string());
            let block = pinned(&named, live).unwrap_or_else(|| named.clone());
            // Either way of writing it goes, so unblocking a tool clears a
            // block written before it was stored by server.
            let list = &mut settings.blocked_tools;
            list.retain(|existing| *existing != block && *existing != named);
            if blocked {
                list.push(block);
                list.sort();
            }
        }
        ClientBlockKind::AllowedServer => {
            let list = &mut settings.allowed_servers;
            list.retain(|existing| existing != target);
            if blocked {
                list.push(target.to_string());
                list.sort();
                // On the list means the client gets it.
                settings
                    .blocked_servers
                    .retain(|existing| existing != target);
            } else {
                // Off the list is all of it.
                settings
                    .allowed_tools
                    .retain(|allowed| allowed.server != target);
                settings.only_allowed = had_allow_list;
            }
        }
        ClientBlockKind::AllowList => {
            let servers: Vec<String> = config.servers.keys().cloned().collect();
            if blocked {
                if !settings.has_allow_list() {
                    settings.allowed_servers = servers
                        .into_iter()
                        .filter(|server| !settings.blocked_servers.contains(server))
                        .collect();
                    settings.allowed_servers.sort();
                    settings.blocked_servers.clear();
                }
                settings.only_allowed = true;
            } else if settings.has_allow_list() {
                let allowed = std::mem::take(&mut settings.allowed_servers);
                settings.allowed_tools.clear();
                settings.only_allowed = false;
                settings.blocked_servers.extend(
                    servers
                        .into_iter()
                        .filter(|server| !allowed.contains(server)),
                );
                settings.blocked_servers.sort();
                settings.blocked_servers.dedup();
            }
        }
        ClientBlockKind::AllowedTool => {
            // An allow list is exact, so a tool goes on it only once Plug
            // knows which server's tool it is. One already on it can be
            // taken off by the same name or as `server/tool`.
            let found = live.tool_behind(target).or_else(|| {
                target
                    .split_once('/')
                    .map(|(server, tool)| (server.to_string(), tool.to_string()))
                    .filter(|_| !blocked)
            });
            let Some((server, tool)) = found else {
                anyhow::bail!(
                    "Plug lists no tool called `{target}`; run `plug tools -v` to see their names"
                );
            };
            let allowed = crate::config::AllowedTool { server, tool };
            let list = &mut settings.allowed_tools;
            list.retain(|existing| *existing != allowed);
            if blocked {
                list.push(allowed);
                list.sort();
            } else {
                settings.only_allowed = had_allow_list;
            }
        }
    }
    if settings.is_empty() {
        config.clients.remove(key);
    }
    Ok(())
}

fn rename_server(
    config: &mut Config,
    old_name: &str,
    new_name: &str,
    live: &dyn Live,
) -> anyhow::Result<OperatorServerSummary> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        anyhow::bail!("new server name cannot be empty");
    }
    crate::config::sanitize_server_name_for_path(new_name)
        .map_err(|error| anyhow::anyhow!("invalid server name `{new_name}`: {error}"))?;
    if !config.servers.contains_key(old_name) {
        anyhow::bail!("unknown server `{old_name}`");
    }
    if new_name == old_name {
        let server = &config.servers[old_name];
        return Ok(OperatorServerSummary::from_config(
            old_name.to_string(),
            server,
        ));
    }
    check_new_name(config, new_name)?;
    config
        .http
        .refuse_plug_itself(new_name, &config.servers[old_name])?;
    config.rename_server(
        old_name,
        new_name,
        &Known {
            reported: &|server| live.reported_name(server),
            tools: live.tools_of(old_name),
        },
    );
    Ok(OperatorServerSummary::from_config(
        new_name.to_string(),
        &config.servers[new_name],
    ))
}

/// `block` by server and tool, when it is a plain listed name and a tool is
/// listed under it. A rule with `*` in it stays a rule.
fn pinned(block: &ToolBlock, live: &dyn Live) -> Option<ToolBlock> {
    let ToolBlock::Named(name) = block else {
        return None;
    };
    if name.contains('*') {
        return None;
    }
    let (server, tool) = live.tool_behind(name)?;
    Some(ToolBlock::Of { server, tool })
}

/// Store by server and tool every block that was written by listed name and
/// names a tool Plug lists. One it lists no tool under is left as written,
/// and still holds by that name.
fn pin_tool_blocks(config: &mut Config, live: &dyn Live) {
    for settings in config.clients.values_mut() {
        let mut changed = false;
        for block in &mut settings.blocked_tools {
            if let Some(by_server) = pinned(block, live) {
                *block = by_server;
                changed = true;
            }
        }
        if changed {
            settings.blocked_tools.sort();
            settings.blocked_tools.dedup();
        }
    }
}

/// Atomically replace `path` with a pretty-printed `Config`.
///
/// This is the only persist path for operator mutations. Load goes through
/// figment into `Config`, then this writes `toml::to_string_pretty` of that
/// struct. Comments, unknown keys, and original key order cannot survive that
/// round-trip. `toml_edit` is not a workspace dependency; do not add a second
/// TOML stack here just to keep comments.
pub fn persist_config_atomic(path: &Path, config: &Config) -> anyhow::Result<()> {
    let errors = validate_as_written(config, path);
    if !errors.is_empty() {
        anyhow::bail!(errors.join("; "));
    }
    let contents = toml::to_string_pretty(config)?;
    crate::fs_perm::write_private_atomic(path, contents.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A test's tool lookup, with no server reporting a name.
    impl<F: Fn(&str) -> Option<(String, String)>> Live for F {
        fn tool_behind(&self, listed: &str) -> Option<(String, String)> {
            self(listed)
        }
        fn reported_name(&self, _server: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn a_client_that_signs_in_again_takes_over_its_old_settings() {
        let mut config = Config::default();
        label_client(&mut config, "oauth:old", "GrokBot", ClientLabel::Name).unwrap();
        label_client(&mut config, "oauth:old", "Cloud", ClientLabel::Place).unwrap();
        label_client(&mut config, "oauth:new", "Cursor 2", ClientLabel::Name).unwrap();

        move_client_settings(&mut config, "oauth:old", "oauth:new").unwrap();

        assert!(!config.clients.contains_key("oauth:old"));
        let moved = &config.clients["oauth:new"];
        assert_eq!(moved.name.as_deref(), Some("GrokBot"));
        assert_eq!(moved.place.as_deref(), Some("Cloud"));
    }

    #[test]
    fn taking_over_a_client_with_no_settings_leaves_none() {
        let mut config = Config::default();
        label_client(&mut config, "oauth:new", "Cursor 2", ClientLabel::Name).unwrap();

        move_client_settings(&mut config, "oauth:old", "oauth:new").unwrap();

        assert!(config.clients.is_empty());
        assert!(move_client_settings(&mut config, "oauth:new", "oauth:new").is_err());
    }

    fn fixture_path() -> PathBuf {
        crate::paths::test::scratch("operator").join("config.toml")
    }

    fn server_with_secrets() -> ServerConfig {
        toml::from_str(
            r#"
transport = "http"
url = "https://example.test/mcp"
auth_token = "bearer-abc"

[env]
API_KEY = "sk-live-123"
"#,
        )
        .unwrap()
    }

    fn rename(path: &Path, key: &str, name: &str) -> anyhow::Result<Config> {
        apply_operator_mutation(
            path,
            OperatorMutation::RenameClient {
                key: key.into(),
                name: name.into(),
            },
        )
        .map(|(config, _)| config)
    }

    #[test]
    fn where_a_client_runs_is_stored_beside_its_name_and_removed_alone() {
        let path = fixture_path();
        let key = "oauth:abc";
        let place = |text: &str| {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetClientPlace {
                    key: key.into(),
                    place: text.into(),
                },
            )
            .map(|(config, _)| config)
        };

        rename(&path, key, "Claude Code").unwrap();
        let config = place("  Work laptop ").unwrap();
        assert_eq!(config.clients[key].place.as_deref(), Some("Work laptop"));
        assert_eq!(config.clients[key].name.as_deref(), Some("Claude Code"));

        let config = place("").unwrap();
        assert_eq!(config.clients[key].place, None);
        assert_eq!(config.clients[key].name.as_deref(), Some("Claude Code"));
        assert!(place("a\u{7}b").is_err());
    }

    #[test]
    fn a_client_name_is_stored_under_its_key_and_an_empty_name_removes_it() {
        let path = fixture_path();
        let key = "host:/Users/someone/.hermes/bin/python3";

        rename(&path, key, "  Hermes  ").unwrap();
        let stored = load_editable_config(&path).unwrap();
        assert_eq!(stored.clients[key].name.as_deref(), Some("Hermes"));

        let config = rename(&path, key, "").unwrap();
        assert!(config.clients.is_empty());
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .any(|line| line.starts_with("[clients")),
            "a config with no named client must not grow an empty table"
        );
    }

    #[test]
    fn a_client_name_that_would_break_a_row_is_refused() {
        let path = fixture_path();
        assert!(rename(&path, "cursor", &"x".repeat(61)).is_err());
        assert!(rename(&path, "cursor", "two\nlines").is_err());
        assert!(rename(&path, "  ", "Name").is_err());
        assert!(!path.exists(), "a refused rename must not write the config");
    }

    #[test]
    fn a_taken_name_is_refused_with_its_own_code() {
        let path = fixture_path();
        let add = || {
            apply_operator_mutation(
                &path,
                OperatorMutation::AddServer {
                    name: "workspace".into(),
                    server: server_with_secrets(),
                },
            )
        };
        add().unwrap();
        let error = add().unwrap_err().context("mutation failed");
        assert_eq!(
            error.root_cause().to_string(),
            "server `workspace` already exists"
        );
        assert_eq!(NameTaken::code_or(&error, "OTHER"), NameTaken::CODE);
        let other = anyhow::anyhow!("server `workspace` already exists");
        assert_eq!(NameTaken::code_or(&other, "OTHER"), "OTHER");
    }

    #[test]
    fn plug_itself_is_refused_as_a_new_or_edited_server_but_others_still_save() {
        let path = fixture_path();
        let plug_itself = || ServerConfig {
            transport: crate::config::TransportType::Http,
            url: Some("http://localhost:3282/mcp".into()),
            ..Default::default()
        };
        let add = |name: &str, server| {
            apply_operator_mutation(
                &path,
                OperatorMutation::AddServer {
                    name: name.into(),
                    server,
                },
            )
        };
        assert!(add("loop", plug_itself()).is_err());
        assert!(!path.exists(), "a refused add must not write the config");

        add("workspace", server_with_secrets()).unwrap();
        let edit = apply_operator_mutation(
            &path,
            OperatorMutation::UpdateServer {
                name: "workspace".into(),
                server: plug_itself(),
            },
        );
        assert!(edit.is_err());

        std::fs::write(
            &path,
            "[servers.loop]\ntransport = \"http\"\nurl = \"http://localhost:3282/mcp\"\n",
        )
        .unwrap();
        let (config, _) = add("workspace", server_with_secrets()).unwrap();
        assert!(config.servers.contains_key("loop"));
    }

    #[test]
    fn a_second_account_is_the_same_server_under_another_name() {
        let path = fixture_path();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "workspace".into(),
                server: server_with_secrets(),
            },
        )
        .unwrap();

        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::AddAccount {
                server: "workspace".into(),
                account: "personal".into(),
            },
        )
        .unwrap();

        assert_eq!(result.server.unwrap().name, "workspace-personal");
        let copy = &config.servers["workspace-personal"];
        // The copy is made where the secrets can be read, so it keeps them.
        assert_eq!(
            copy.auth_token.as_ref().map(|token| token.as_str()),
            Some("bearer-abc")
        );
        assert_eq!(copy.env["API_KEY"], "sk-live-123");
        // The built-in Google groups carry over, named for the account.
        assert!(config.servers["workspace"].tool_groups.is_empty());
        assert!(copy.tool_groups.iter().any(|g| g.prefix == "GmailPersonal"));
        assert!(
            copy.tool_groups
                .iter()
                .all(|g| g.prefix.ends_with("Personal"))
        );
    }

    #[test]
    fn a_second_account_of_workspace_under_any_name_gets_its_groups() {
        struct Reports(&'static str);
        impl Live for Reports {
            fn tool_behind(&self, _listed: &str) -> Option<(String, String)> {
                None
            }
            fn reported_name(&self, _server: &str) -> Option<String> {
                Some(self.0.to_string())
            }
        }
        let path = fixture_path();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "google".into(),
                server: server_with_secrets(),
            },
        )
        .unwrap();
        let add = || OperatorMutation::AddAccount {
            server: "google".into(),
            account: "work".into(),
        };

        let (config, _) =
            apply_operator_mutation_knowing(&path, add(), &Reports("google_workspace")).unwrap();
        let copy = &config.servers["google-work"];
        assert!(copy.tool_groups.iter().any(|g| g.prefix == "GmailWork"));

        apply_operator_mutation(
            &path,
            OperatorMutation::RemoveServer {
                name: "google-work".into(),
            },
        )
        .unwrap();
        let (config, _) =
            apply_operator_mutation_knowing(&path, add(), &Reports("another server")).unwrap();
        assert!(config.servers["google-work"].tool_groups.is_empty());
    }

    #[test]
    fn a_second_account_is_refused_when_it_cannot_be_named() {
        let path = fixture_path();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "slack".into(),
                server: server_with_secrets(),
            },
        )
        .unwrap();
        let add = |server: &str, account: &str| {
            apply_operator_mutation(
                &path,
                OperatorMutation::AddAccount {
                    server: server.into(),
                    account: account.into(),
                },
            )
        };

        assert!(add("missing", "work").is_err());
        assert!(add("slack", "").is_err());
        assert!(add("slack", "Work Team").is_err());
        assert!(add("slack", "2nd").is_err());
        assert!(add("slack", "work").is_ok());
        assert!(add("slack", "work").is_err(), "the name is taken");
        let config = load_editable_config(&path).unwrap();
        assert_eq!(config.servers.len(), 2);
    }

    #[test]
    fn saving_a_redacted_read_back_keeps_the_stored_secrets() {
        let path = fixture_path();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "figma".into(),
                server: server_with_secrets(),
            },
        )
        .unwrap();

        // What an operator client sees, edited the way an editor edits it.
        let mut edited = load_editable_config(&path).unwrap().servers["figma"].redacted();
        edited.url = Some("https://example.test/v2".to_string());

        let (config, _) = apply_operator_mutation(
            &path,
            OperatorMutation::UpdateServer {
                name: "figma".into(),
                server: edited,
            },
        )
        .unwrap();

        let saved = &config.servers["figma"];
        assert_eq!(
            saved.auth_token.as_ref().map(|token| token.as_str()),
            Some("bearer-abc")
        );
        assert_eq!(saved.env["API_KEY"], "sk-live-123");
        assert_eq!(saved.url.as_deref(), Some("https://example.test/v2"));
    }

    #[test]
    fn tool_toggle_round_trips_through_disabled_tools() {
        let path = fixture_path();
        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::SetToolEnabled {
                tool: "figma__get_file".into(),
                enabled: false,
            },
        )
        .unwrap();
        assert_eq!(config.disabled_tools, vec!["figma__get_file".to_string()]);
        assert_eq!(
            result.disabled_tools,
            Some(vec!["figma__get_file".to_string()])
        );

        let (config, _) = apply_operator_mutation(
            &path,
            OperatorMutation::SetToolEnabled {
                tool: "figma__get_file".into(),
                enabled: true,
            },
        )
        .unwrap();
        assert!(config.disabled_tools.is_empty());
    }

    fn imported(name: &str, source_target: &str, command: &str) -> crate::import::ImportedServer {
        crate::import::ImportedServer {
            name: name.to_string(),
            source_target: source_target.to_string(),
            server: ServerConfig {
                command: Some(command.to_string()),
                ..Default::default()
            },
        }
    }

    /// Imported servers go in together, a taken name renamed, and the
    /// result names each as it went in. One the config cannot hold keeps
    /// them all out.
    #[test]
    fn imported_servers_go_in_together_under_free_names() {
        let path = fixture_path();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "github".into(),
                server: ServerConfig {
                    command: Some("gh-mcp".into()),
                    ..Default::default()
                },
            },
        )
        .unwrap();

        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::ImportServers {
                servers: vec![
                    imported("github", "cursor", "npx"),
                    imported("github", "cursor", "uvx"),
                    imported("notes", "cursor", "notes-mcp"),
                ],
            },
        )
        .unwrap();
        let names: Vec<String> = result
            .imported
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, ["github-cursor", "github-cursor-2", "notes"]);
        assert_eq!(
            config.servers["github"].command.as_deref(),
            Some("gh-mcp"),
            "a taken name is never written over"
        );

        let refused = apply_operator_mutation(
            &path,
            OperatorMutation::ImportServers {
                servers: vec![
                    imported("calendar", "cursor", "cal-mcp"),
                    crate::import::ImportedServer {
                        server: ServerConfig::default(),
                        ..imported("broken", "cursor", "")
                    },
                ],
            },
        );
        assert!(refused.is_err());
        let config = load_editable_config(&path).unwrap();
        assert!(!config.servers.contains_key("calendar"));
    }

    /// A client's lazy-tool setting is stored under its slug, replacing one
    /// under an alias, and `auto` removes it.
    #[test]
    fn a_lazy_tool_setting_is_stored_once_per_client() {
        use crate::types::LazyToolSetting;
        let path = fixture_path();
        let mut config = Config::default();
        config
            .lazy_tools
            .clients
            .insert("codex".into(), LazyToolSetting::Native);
        persist_config_atomic(&path, &config).unwrap();
        let set = |setting| {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetLazyTools {
                    client: "codex-cli".into(),
                    setting,
                },
            )
            .map(|(config, _)| config.lazy_tools.clients)
        };

        let clients = set(LazyToolSetting::Bridge).unwrap();
        assert_eq!(
            clients.into_iter().collect::<Vec<_>>(),
            [("codex-cli".to_string(), LazyToolSetting::Bridge)]
        );
        assert!(set(LazyToolSetting::Auto).unwrap().is_empty());
        let unknown = apply_operator_mutation(
            &path,
            OperatorMutation::SetLazyTools {
                client: "nope".into(),
                setting: LazyToolSetting::Bridge,
            },
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn remote_access_is_saved_tidy_and_an_empty_address_removes_it() {
        use crate::config::DownstreamAuthMode;
        let path = fixture_path();
        let set = |url: &str, auth_mode| {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetRemoteAccess {
                    public_base_url: Some(url.to_string()),
                    auth_mode,
                },
            )
            .map(|(config, _)| config.http)
        };

        let http = set(" https://plug.example.com/ ", DownstreamAuthMode::Oauth).unwrap();
        assert_eq!(
            http.public_base_url.as_deref(),
            Some("https://plug.example.com")
        );
        assert_eq!(http.auth_mode, DownstreamAuthMode::Oauth);
        // Passkey sign-in needs an address, so taking it away is refused.
        assert!(set("", DownstreamAuthMode::Oauth).is_err());
        let http = set("", DownstreamAuthMode::Auto).unwrap();
        assert_eq!(http.public_base_url, None);
        assert_eq!(http.auth_mode, DownstreamAuthMode::Auto);
    }

    #[test]
    fn the_newer_mcp_version_is_let_in_for_clients_and_servers_apart() {
        let path = fixture_path();
        let (config, _) = apply_operator_mutation(
            &path,
            OperatorMutation::SetModernProtocol {
                clients: true,
                servers: false,
            },
        )
        .unwrap();
        assert!(config.http.modern_downstream_enabled);
        assert!(!config.modern_upstream_enabled);
    }

    #[test]
    fn disabling_a_tool_twice_does_not_duplicate_the_pattern() {
        let path = fixture_path();
        for _ in 0..2 {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetToolEnabled {
                    tool: "figma__get_file".into(),
                    enabled: false,
                },
            )
            .unwrap();
        }
        let config = load_editable_config(&path).unwrap();
        assert_eq!(config.disabled_tools, vec!["figma__get_file".to_string()]);
    }

    #[test]
    fn enabling_one_tool_refuses_to_widen_a_covering_wildcard() {
        let path = fixture_path();
        let config = Config {
            disabled_tools: vec!["figma__*".to_string()],
            ..Default::default()
        };
        persist_config_atomic(&path, &config).unwrap();

        let error = apply_operator_mutation(
            &path,
            OperatorMutation::SetToolEnabled {
                tool: "figma__get_file".into(),
                enabled: true,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("figma__*"), "{error}");

        // The refusal must leave the pattern in place rather than half-applying.
        let config = load_editable_config(&path).unwrap();
        assert_eq!(config.disabled_tools, vec!["figma__*".to_string()]);
    }

    #[test]
    fn a_saved_config_is_owner_only_and_leaves_no_temporary_file() {
        let path = fixture_path();
        let server: ServerConfig = serde_json::from_value(serde_json::json!({
            "command": "echo"
        }))
        .unwrap();
        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "search".into(),
                server,
            },
        )
        .unwrap();
        assert!(config.servers.contains_key("search"));
        assert_eq!(result.server.unwrap().name, "search");
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml"]);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn mutation_persists_changed_server_and_tool() {
        let path = fixture_path();
        std::fs::write(
            &path,
            "[servers.search]\ncommand = \"echo\"\nenabled = true\n",
        )
        .unwrap();

        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::SetServerEnabled {
                name: "search".into(),
                enabled: false,
            },
        )
        .unwrap();
        assert!(!config.servers["search"].enabled);
        assert!(!result.server.as_ref().unwrap().enabled);

        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::SetToolEnabled {
                tool: "search__lookup".into(),
                enabled: false,
            },
        )
        .unwrap();
        assert_eq!(config.disabled_tools, vec!["search__lookup".to_string()]);
        assert_eq!(
            result.disabled_tools,
            Some(vec!["search__lookup".to_string()])
        );

        let reloaded = load_editable_config(&path).unwrap();
        assert!(!reloaded.servers["search"].enabled);
        assert_eq!(reloaded.disabled_tools, vec!["search__lookup".to_string()]);
    }

    #[test]
    fn persist_config_atomic_drops_toml_comments() {
        let path = fixture_path();
        std::fs::write(
            &path,
            concat!(
                "# keep this document comment\n",
                "[servers.search]\n",
                "# keep this server comment\n",
                "command = \"echo\" # command note\n",
                "enabled = true\n",
            ),
        )
        .unwrap();

        apply_operator_mutation(
            &path,
            OperatorMutation::SetServerEnabled {
                name: "search".into(),
                enabled: false,
            },
        )
        .unwrap();

        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert!(
            !rewritten.contains("# keep this document comment"),
            "{rewritten}"
        );
        assert!(
            !rewritten.contains("# keep this server comment"),
            "{rewritten}"
        );
        assert!(!rewritten.contains("# command note"), "{rewritten}");

        let reloaded = load_editable_config(&path).unwrap();
        assert!(!reloaded.servers["search"].enabled);
    }
    #[test]
    fn a_client_block_round_trips_and_leaves_no_empty_entry() {
        let path = fixture_path();
        std::fs::write(
            &path,
            "[servers.git]\ncommand = \"git-mcp\"\n\n[clients.cursor]\nname = \"Work Cursor\"\n",
        )
        .unwrap();
        let block = |key: &str, kind, target: &str, blocked| {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetClientBlock {
                    key: key.to_string(),
                    kind,
                    target: target.to_string(),
                    blocked,
                },
            )
        };

        // A server has to exist to be blocked; a tool pattern is free text.
        assert!(block("pi", ClientBlockKind::Server, "gti", true).is_err());
        block("pi", ClientBlockKind::Server, "git", true).unwrap();
        block("pi", ClientBlockKind::Server, "git", true).unwrap();
        block("pi", ClientBlockKind::Tool, "slack__*", true).unwrap();
        let (config, _) = block("cursor", ClientBlockKind::Tool, "git__push", true).unwrap();
        assert_eq!(config.clients["pi"].blocked_servers, ["git"]);
        assert_eq!(config.clients["pi"].blocked_tools, ["slack__*".into()]);
        assert_eq!(
            config.clients["cursor"].name.as_deref(),
            Some("Work Cursor")
        );

        let reloaded = crate::config::load_config(Some(&path)).unwrap();
        assert_eq!(reloaded.clients, config.clients);

        block("pi", ClientBlockKind::Server, "git", false).unwrap();
        let (config, _) = block("pi", ClientBlockKind::Tool, "slack__*", false).unwrap();
        assert!(!config.clients.contains_key("pi"), "nothing left to keep");
        // Unblocking keeps the name, and unblocking what was never blocked
        // is not an error.
        let (config, _) = block("cursor", ClientBlockKind::Tool, "git__push", false).unwrap();
        assert_eq!(
            config.clients["cursor"].name.as_deref(),
            Some("Work Cursor")
        );
        block("nobody", ClientBlockKind::Server, "gone", false).unwrap();
    }

    #[test]
    fn an_allow_list_names_servers_and_tools_plug_knows() {
        use crate::config::AllowedTool;

        let path = fixture_path();
        std::fs::write(&path, "[servers.git]\ncommand = \"git-mcp\"\n").unwrap();
        let tool_behind = |listed: &str| {
            (listed == "Code__push").then(|| ("git".to_string(), "push".to_string()))
        };
        let allow = |kind, target: &str, allowed| {
            apply_operator_mutation_knowing(
                &path,
                OperatorMutation::SetClientBlock {
                    key: "radar".to_string(),
                    kind,
                    target: target.to_string(),
                    blocked: allowed,
                },
                &tool_behind,
            )
        };

        assert!(allow(ClientBlockKind::AllowedServer, "gti", true).is_err());
        // A tool Plug does not list cannot go on: the list is exact.
        assert!(allow(ClientBlockKind::AllowedTool, "Code__pull", true).is_err());
        allow(ClientBlockKind::AllowedServer, "git", true).unwrap();
        allow(ClientBlockKind::AllowedTool, "Code__push", true).unwrap();
        let (config, _) = allow(ClientBlockKind::AllowedTool, "Code__push", true).unwrap();
        let push = AllowedTool {
            server: "git".to_string(),
            tool: "push".to_string(),
        };
        assert_eq!(config.clients["radar"].allowed_servers, ["git"]);
        assert_eq!(config.clients["radar"].allowed_tools, [push]);
        assert_eq!(
            crate::config::load_config(Some(&path)).unwrap().clients,
            config.clients
        );

        // Off by the server's own name too, for a tool no longer listed.
        allow(ClientBlockKind::AllowedTool, "git/push", false).unwrap();
        let (config, _) = allow(ClientBlockKind::AllowedServer, "git", false).unwrap();
        // An emptied list still holds: nothing, not everything.
        assert!(config.clients["radar"].has_allow_list());
        assert!(config.clients["radar"].allowed_servers.is_empty());
        assert_eq!(
            crate::config::load_config(Some(&path)).unwrap().clients,
            config.clients
        );

        // Ending the list keeps the client from what was not on it, and
        // starting one again puts on it what the client gets.
        let (config, _) = allow(ClientBlockKind::AllowList, "*", false).unwrap();
        assert!(!config.clients["radar"].has_allow_list());
        assert_eq!(config.clients["radar"].blocked_servers, ["git"]);
        let (config, _) = allow(ClientBlockKind::AllowList, "*", true).unwrap();
        assert!(config.clients["radar"].has_allow_list());
        assert!(config.clients["radar"].blocked_servers.is_empty());
        assert!(config.clients["radar"].allowed_servers.is_empty());
        allow(ClientBlockKind::AllowedServer, "git", true).unwrap();
        let (config, _) = allow(ClientBlockKind::AllowList, "*", false).unwrap();
        assert!(
            !config.clients.contains_key("radar"),
            "nothing left to keep"
        );

        // Taking off what was never on starts no list.
        let (config, _) = allow(ClientBlockKind::AllowedServer, "git", false).unwrap();
        assert!(!config.clients.contains_key("radar"));
    }

    #[test]
    fn removing_a_server_takes_it_off_every_allow_list() {
        let path = fixture_path();
        std::fs::write(
            &path,
            "[servers.git]\ncommand = \"git-mcp\"\n\n[clients.radar]\nallowed_servers = [\"git\"]\n",
        )
        .unwrap();
        let (config, _) = apply_operator_mutation_knowing(
            &path,
            OperatorMutation::RemoveServer {
                name: "git".to_string(),
            },
            &Offline,
        )
        .unwrap();
        // A server added later under the same name is not one it gets, and
        // the emptied list still holds.
        assert!(config.clients["radar"].allowed_servers.is_empty());
        assert!(config.clients["radar"].has_allow_list());
    }

    #[test]
    fn a_tool_block_is_stored_by_server_and_tool_and_old_ones_are_brought_over() {
        use crate::config::ToolBlock;

        let path = fixture_path();
        // Written by listed name, as every block was: one of a tool Plug
        // lists, one of a tool it does not, one that is a rule, and one
        // already by server.
        std::fs::write(
            &path,
            r#"[servers.git]
command = "git-mcp"

[clients.pi]
blocked_tools = ["Code__push", "gone__tool", "slack__*", { server = "git", tool = "tag" }]

[clients.cursor]
blocked_tools = ["code__push", "Code__push"]
"#,
        )
        .unwrap();
        // `Code__push` and `Code__send` are the same tool, before and after
        // a rename.
        let tool_behind = |listed: &str| {
            ["code__push", "code__send"]
                .contains(&listed.to_ascii_lowercase().as_str())
                .then(|| ("git".to_string(), "push".to_string()))
        };
        let of = |tool: &str| ToolBlock::Of {
            server: "git".to_string(),
            tool: tool.to_string(),
        };
        let block = |key: &str, target: &str, blocked| {
            apply_operator_mutation_knowing(
                &path,
                OperatorMutation::SetClientBlock {
                    key: key.to_string(),
                    kind: ClientBlockKind::Tool,
                    target: target.to_string(),
                    blocked,
                },
                &tool_behind,
            )
            .unwrap()
            .0
        };

        // The file as it was still loads, and means what it says.
        let loaded = crate::config::load_config(Some(&path)).unwrap();
        assert_eq!(loaded.clients["pi"].blocked_tools.len(), 4);
        assert_eq!(loaded.clients["pi"].blocked_tools[0], "Code__push".into());

        // Saving anything brings the old blocks over.
        let config = pin_tool_blocks_in_file(&path, &tool_behind).unwrap();
        assert_eq!(
            config.clients["pi"].blocked_tools,
            [
                of("push"),
                of("tag"),
                "gone__tool".into(),
                "slack__*".into()
            ]
        );
        assert_eq!(config.clients["cursor"].blocked_tools, [of("push")]);
        let reloaded = crate::config::load_config(Some(&path)).unwrap();
        assert_eq!(reloaded.clients, config.clients);
        // Without the tools known, nothing is touched.
        let unknowing = pin_tool_blocks_in_file(&path, &Offline).unwrap();
        assert_eq!(unknowing.clients, config.clients);

        // A new block lands in the same form, whatever name the tool goes
        // by that day, and unblocking under the other name clears it.
        let config = block("codex", "Code__send", true);
        assert_eq!(config.clients["codex"].blocked_tools, [of("push")]);
        let config = block("codex", "Code__push", true);
        assert_eq!(config.clients["codex"].blocked_tools, [of("push")]);
        let config = block("codex", "code__push", false);
        assert!(!config.clients.contains_key("codex"));
        // A rule and an unknown name are kept as typed and removed as typed.
        let config = block("codex", "code__*", true);
        assert_eq!(config.clients["codex"].blocked_tools, ["code__*".into()]);
        let config = block("codex", "code__*", false);
        assert!(!config.clients.contains_key("codex"));
    }

    #[test]
    fn a_watch_is_added_once_and_removed_by_event_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"[http]
modern_downstream_enabled = true
auth_mode = "oauth"
public_base_url = "https://plug.example.com"
oauth_scopes = ["tools:read", "events:subscribe"]

[servers.mail]
command = "mail-mcp"
"#,
        )
        .unwrap();
        let watch = |name: &str, server: &str| crate::events::WatchConfig {
            name: name.to_string(),
            server: server.to_string(),
            tool: "unread".to_string(),
            arguments: serde_json::Map::new(),
            every_secs: 60,
            allow_writes: false,
        };
        let add = |watch| apply_operator_mutation(&path, OperatorMutation::AddWatch { watch });

        let (config, _) = add(watch("inbox", "mail")).unwrap();
        let set = |setting: &str| {
            apply_operator_mutation(
                &path,
                OperatorMutation::SetEventExpiration {
                    event: "mail.inbox".into(),
                    setting: setting.into(),
                },
            )
        };
        assert!(set("0").is_err());
        assert!(set("forever").is_err());
        set("permanent").unwrap();
        assert_eq!(
            crate::config::load_config(Some(&path))
                .unwrap()
                .events
                .policy("mail.inbox"),
            Some("permanent".parse().unwrap())
        );
        set("7200").unwrap();
        assert_eq!(
            crate::config::load_config(Some(&path))
                .unwrap()
                .events
                .policy("mail.inbox"),
            Some("7200".parse().unwrap())
        );
        assert_eq!(
            config.events.policy("mail.inbox"),
            Some("automatic".parse().unwrap())
        );
        assert_eq!(config.events.watch.len(), 1);
        assert!(add(watch("inbox", "mail")).is_err(), "same event twice");
        assert!(add(watch("inbox", "gone")).is_err(), "unknown server");
        assert!(add(watch("In Box", "mail")).is_err(), "bad name");

        let reloaded = crate::config::load_config(Some(&path)).unwrap();
        assert_eq!(reloaded.events.watch, config.events.watch);

        let remove = |event: &str| {
            apply_operator_mutation(
                &path,
                OperatorMutation::RemoveWatch {
                    event: event.to_string(),
                },
            )
        };
        assert!(remove("mail.other").is_err());
        let (config, _) = remove("mail.inbox").unwrap();
        assert!(config.events.is_empty());
    }

    #[test]
    fn renaming_a_server_carries_its_rules_tools_and_watches() {
        let dir = crate::paths::test::scratch("rename-server");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            r#"
disabled_tools = ["parallel-mcp__slow_search", "other__tool"]
priority_tools = ["parallel-mcp__quick_search"]

[http]
bind_address = "127.0.0.1"
port = 3282
auth_mode = "oauth"
modern_downstream_enabled = true
public_base_url = "https://plug.example.com"
oauth_scopes = ["tools:read", "events:subscribe"]

[servers.parallel-mcp]
transport = "http"
url = "https://mcp.parallel.ai/mcp"
auth = "oauth"

[servers.other]
command = "echo"

[clients.cursor]
blocked_servers = ["parallel-mcp"]
allowed_servers = ["parallel-mcp", "other"]
blocked_tools = [{ server = "parallel-mcp", tool = "delete" }, "parallel-mcp__bulk_*"]
allowed_tools = [{ server = "parallel-mcp", tool = "search" }]

[[events.watch]]
name = "updates"
server = "parallel-mcp"
tool = "search"
every_secs = 60
"#,
        )
        .unwrap();

        let (config, result) = apply_operator_mutation(
            &path,
            OperatorMutation::RenameServer {
                old_name: "parallel-mcp".to_string(),
                new_name: "parallel".to_string(),
            },
        )
        .unwrap();
        assert_eq!(result.server.unwrap().name, "parallel");
        assert!(!config.servers.contains_key("parallel-mcp"));
        assert!(config.servers.contains_key("parallel"));
        assert_eq!(
            config.disabled_tools,
            vec!["parallel__slow_search", "other__tool"]
        );
        assert_eq!(config.priority_tools, vec!["parallel__quick_search"]);
        let cursor = &config.clients["cursor"];
        assert_eq!(cursor.blocked_servers, vec!["parallel"]);
        assert_eq!(cursor.allowed_servers, vec!["other", "parallel"]);
        assert_eq!(
            cursor.allowed_tools,
            vec![crate::config::AllowedTool {
                server: "parallel".to_string(),
                tool: "search".to_string(),
            }]
        );
        assert!(cursor.blocked_tools.contains(&ToolBlock::Of {
            server: "parallel".to_string(),
            tool: "delete".to_string(),
        }));
        assert!(
            cursor
                .blocked_tools
                .contains(&ToolBlock::Named("parallel__bulk_*".to_string()))
        );
        assert_eq!(config.events.watch[0].server, "parallel");

        // Refuses taken, unknown, and reserved names.
        assert!(
            apply_operator_mutation(
                &path,
                OperatorMutation::RenameServer {
                    old_name: "parallel".to_string(),
                    new_name: "other".to_string(),
                },
            )
            .is_err()
        );
        assert!(
            apply_operator_mutation(
                &path,
                OperatorMutation::RenameServer {
                    old_name: "parallel".to_string(),
                    new_name: "plug".to_string(),
                },
            )
            .is_err()
        );
        assert!(
            apply_operator_mutation(
                &path,
                OperatorMutation::RenameServer {
                    old_name: "missing".to_string(),
                    new_name: "renamed".to_string(),
                },
            )
            .is_err()
        );
    }

    /// Rename `old` to `new` offline in a file holding `config`.
    fn renamed(config: &str, old: &str, new: &str) -> Config {
        let path = crate::paths::test::scratch("rename-patterns").join("config.toml");
        std::fs::write(&path, config).unwrap();
        let mutation = OperatorMutation::RenameServer {
            old_name: old.to_string(),
            new_name: new.to_string(),
        };
        apply_operator_mutation(&path, mutation).unwrap().0
    }

    /// The app and the command line store the name Plug lists a tool under,
    /// `Slack__x` for the server `slack`.
    #[test]
    fn a_tool_off_by_its_listed_name_stays_off_when_its_server_is_renamed() {
        // Server, entry, new name, a name the tool is listed under after.
        for (old, entry, new, listed) in [
            ("slack", "Slack__send", "chat", "Chat__send"),
            ("slack", "slack__send", "chat", "Chat__send"),
            ("slack", "Slack__*", "chat", "Chat__anything"),
            ("slack", "Slack*", "chat", "Chat__anything"),
            ("slack", "*k__send", "chat", "Chat__send"),
            ("github", "GitHub__merge", "code", "Code__merge"),
            ("code", "Code__merge", "github", "GitHub__merge"),
            ("imessage", "IMessage__send", "texts", "Texts__send"),
            ("google-work", "Google-work__send", "work", "Work__send"),
            // Two accounts with a tool of one name.
            (
                "google-work",
                "GmailGoogleWork__send",
                "job",
                "GmailJob__send",
            ),
            ("google-work", "GmailGoogleWork__*", "job", "GmailJob__send"),
            (
                "google-work",
                "GmailGoogleWork2__send",
                "job",
                "GmailJob__send",
            ),
            // `slack` in a tool's own name is left out while it is `slack`.
            ("slack", "Slack__search", "chat", "Chat__slack_search"),
            ("slack", "Slack__sea*", "chat", "Chat__slack_search"),
            ("slack", "Slack__chat_post", "chat", "Chat__post"),
        ] {
            let config = renamed(
                &format!(
                    "disabled_tools = [\"{entry}\"]\npriority_tools = [\"{entry}\"]\n\
                     [servers.{old}]\ncommand = \"echo\"\n\
                     [clients.cursor]\nblocked_tools = [\"{entry}\"]\n"
                ),
                old,
                new,
            );
            let covers = |patterns: &[String]| is_disabled_tool(patterns, listed);
            assert!(covers(&config.disabled_tools), "{entry}: {config:?}");
            assert!(covers(&config.priority_tools), "{entry}: {config:?}");
            let blocks: Vec<String> = config.clients["cursor"]
                .blocked_tools
                .iter()
                .map(|block| block.to_string())
                .collect();
            assert!(covers(&blocks), "{entry}: {blocks:?}");
        }
    }

    /// Two servers can list tools under one prefix. Renaming one must not
    /// turn on what the entry kept off for the other.
    #[test]
    fn a_rename_leaves_what_another_server_still_needs() {
        let config = renamed(
            r#"
disabled_tools = ["Gmail__send", "Slack__send", "*send*", "plug__search_tools"]
[servers.gmail]
command = "echo"
[servers.workspace]
command = "echo"
"#,
            "gmail",
            "mail",
        );
        for listed in [
            "Mail__send",
            "Gmail__send",
            "Slack__send",
            "plug__search_tools",
        ] {
            assert!(is_disabled_tool(&config.disabled_tools, listed), "{listed}");
        }
        assert!(!is_disabled_tool(&config.disabled_tools, "Mail__read"));
        assert!(!is_disabled_tool(&config.disabled_tools, "GmailMail__read"));
    }

    #[test]
    fn no_server_can_be_added_as_plug() {
        let path = crate::paths::test::scratch("reserved-name").join("config.toml");
        let server: ServerConfig =
            serde_json::from_value(serde_json::json!({ "command": "echo" })).unwrap();
        let error = apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: "plug".to_string(),
                server: server.clone(),
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "a server cannot be named `plug`");

        let (_, result) = apply_operator_mutation(
            &path,
            OperatorMutation::ImportServers {
                servers: vec![crate::import::ImportedServer {
                    name: "plug".to_string(),
                    source_target: "cursor".to_string(),
                    server,
                }],
            },
        )
        .unwrap();
        assert_eq!(result.imported.unwrap()[0].name, "plug-cursor");
    }
}
